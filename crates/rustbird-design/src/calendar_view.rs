// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Full-window calendar view: Month / Week / Day layouts over every
//! visible local calendar, a sidebar (mini month, calendar list with
//! colours and visibility, new calendar, `.ics` import/export), and a
//! modal event editor.
//!
//! Times follow `rustbird-calendar`: stored as UTC epochs, displayed
//! converted to the system local zone; all-day events stay naive days.

use super::*;
use gpui::{point, relative, ClickEvent};
use rustbird_calendar::{CalendarEvent, CalendarTask};

/// Height of one hour row in the week/day time grid.
pub(crate) const HOUR_H: f32 = 48.0;

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

/// Calendar colours, assigned by position in the (name-sorted) list.
const CAL_COLORS: [u32; 8] = [
    0x3b82f6, 0x10b981, 0xf59e0b, 0xef4444, 0x8b5cf6, 0x06b6d4, 0xec4899, 0x84cc16,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) enum CalMode {
    #[default]
    Month,
    Week,
    Day,
}

/// One expanded occurrence of an event on a visible calendar.
#[derive(Clone)]
pub(crate) struct Occurrence {
    pub start: i64,
    pub end: i64,
    pub event: std::rc::Rc<CalendarEvent>,
    pub cal_id: String,
    pub color: Hsla,
}

pub(crate) fn cal_color(idx: usize) -> Hsla {
    rgb(CAL_COLORS[idx % CAL_COLORS.len()]).into()
}

/// True when an occurrence's reminder trigger (`minutes` before start)
/// falls within the five-minute firing window ending at `now`.
fn reminder_trigger_due(occ: i64, minutes: i64, now: i64) -> bool {
    let trigger = occ - minutes * 60;
    trigger <= now && now - trigger <= 300
}

/// Monday of the ISO week containing `day` (days since epoch).
pub(crate) fn monday_of(day: i64) -> i64 {
    day - ((weekday_from_days(day) as i64 + 6) % 7)
}

fn month_title(y: i64, m: u32) -> String {
    format!("{} {}", MONTHS[(m.clamp(1, 12) - 1) as usize], y)
}

fn short_month(m: u32) -> &'static str {
    &MONTHS[(m.clamp(1, 12) - 1) as usize][..3]
}

fn hour_label(h: i64) -> String {
    format!("{:02}:00", h)
}

/// Side-by-side layout for overlapping timed events. `spans` must be
/// sorted by start; returns `(lane, lane_count)` per span, where events
/// in one overlap cluster share the same `lane_count`.
pub(crate) fn layout_lanes(spans: &[(i64, i64)]) -> Vec<(usize, usize)> {
    let mut out = vec![(0usize, 1usize); spans.len()];
    let mut lane_ends: Vec<i64> = Vec::new();
    let mut members: Vec<usize> = Vec::new();
    let mut cluster_end = i64::MIN;
    let finish = |members: &mut Vec<usize>, lanes: usize, out: &mut Vec<(usize, usize)>| {
        for &i in members.iter() {
            out[i].1 = lanes.max(1);
        }
        members.clear();
    };
    for (i, &(s, e)) in spans.iter().enumerate() {
        if !members.is_empty() && s >= cluster_end {
            finish(&mut members, lane_ends.len(), &mut out);
            lane_ends.clear();
        }
        let lane = match lane_ends.iter().position(|&end| end <= s) {
            Some(l) => {
                lane_ends[l] = e;
                l
            }
            None => {
                lane_ends.push(e);
                lane_ends.len() - 1
            }
        };
        out[i].0 = lane;
        members.push(i);
        cluster_end = if members.len() == 1 {
            e
        } else {
            cluster_end.max(e)
        };
    }
    finish(&mut members, lane_ends.len(), &mut out);
    out
}

impl DesignApp {
    // --------------------------------------------------------------- data
    pub(crate) fn reload_calendars(&mut self) {
        let store = CalendarStore::new(&self.profile_dir);
        self.calendars = store.list();
        if self.calendars.is_empty() {
            self.calendars = vec![store.ensure_default()];
        }
        if !self
            .calendars
            .iter()
            .any(|c| c.id == self.selected_calendar)
        {
            self.selected_calendar = self
                .calendars
                .first()
                .map(|c| c.id.clone())
                .unwrap_or_else(|| "calendar".into());
        }
    }

    fn cal_visible(&self, id: &str) -> bool {
        !self.settings.hidden_calendars.iter().any(|h| h == id)
    }

    /// CalDAV-mirrored calendars (a `<id>.caldav.json` sync-state
    /// file sits next to the .ics) are read-only mirrors: local
    /// edits would never reach the server, so the editor refuses.
    fn cal_is_mirrored(&self, id: &str) -> bool {
        self.profile_dir
            .join("Calendars")
            .join(format!("{}.caldav.json", rustbird_calendar::slugify(id)))
            .exists()
    }

    fn save_calendar(&mut self, id: &str) {
        if let Some(cal) = self.calendars.iter().find(|c| c.id == id).cloned() {
            if let Err(e) = CalendarStore::new(&self.profile_dir).save(&cal) {
                self.set_status(format!("Calendar save failed: {}", e));
            }
        }
    }

    /// Occurrences on visible calendars overlapping days `[from_day, to_day)`,
    /// sorted all-day first, then by start.
    pub(crate) fn cal_occurrences(&self, from_day: i64, to_day: i64) -> Vec<Occurrence> {
        let local = rustbird_calendar::tz::local_tzid();
        let to_utc = |naive: i64| {
            local
                .as_deref()
                .and_then(|z| rustbird_calendar::tz::local_to_utc(z, naive))
                .unwrap_or(naive)
        };
        let (from, to) = (to_utc(from_day * 86400), to_utc(to_day * 86400));
        let (disp_from, disp_to) = (from_day * 86400, to_day * 86400);
        let mut out = Vec::new();
        for (idx, cal) in self.calendars.iter().enumerate() {
            if !self.cal_visible(&cal.id) {
                continue;
            }
            for ev in &cal.events {
                let dur = ev.duration();
                let event = std::rc::Rc::new(ev.clone());
                for occ in ev.occurrences_between(from - dur.max(1), to) {
                    let (start, end) = if ev.all_day {
                        (occ, occ + dur)
                    } else {
                        let d = |e: i64| {
                            local
                                .as_deref()
                                .and_then(|z| rustbird_calendar::tz::utc_to_local(z, e))
                                .unwrap_or(e)
                        };
                        (d(occ), d(occ + dur))
                    };
                    if start < disp_to && (end > disp_from || (dur == 0 && start >= disp_from)) {
                        out.push(Occurrence {
                            start,
                            end,
                            event: event.clone(),
                            cal_id: cal.id.clone(),
                            color: cal_color(idx),
                        });
                    }
                }
            }
        }
        out.sort_by(|a, b| {
            b.event
                .all_day
                .cmp(&a.event.all_day)
                .then(a.start.cmp(&b.start))
                .then(a.event.summary.cmp(&b.event.summary))
        });
        out
    }

    fn occ_on_day(o: &Occurrence, day: i64) -> bool {
        let (from, to) = (day * 86400, day * 86400 + 86400);
        o.start < to && (o.end > from || (o.end == o.start && o.start >= from))
    }

    pub(crate) fn cal_select_day(&mut self, day: i64) {
        self.cal_selected_day = day;
        let (y, m, _) = civil_from_days(day);
        self.cal_year = y;
        self.cal_month = m;
    }

    fn cal_shift_month(&mut self, delta: i64) {
        let idx = self.cal_year * 12 + (self.cal_month as i64 - 1) + delta;
        self.cal_year = idx.div_euclid(12);
        self.cal_month = idx.rem_euclid(12) as u32 + 1;
    }

    /// Previous/next page in the current view mode.
    pub(crate) fn cal_navigate(&mut self, delta: i64) {
        match self.settings.cal_mode {
            CalMode::Month => {
                let (y, m, d) = civil_from_days(self.cal_selected_day);
                let idx = y * 12 + (m as i64 - 1) + delta;
                let (ny, nm) = (idx.div_euclid(12), idx.rem_euclid(12) as u32 + 1);
                let nd = d.min(rustbird_calendar::days_in_month(ny, nm));
                self.cal_select_day(days_from_civil(ny, nm, nd));
            }
            CalMode::Week => self.cal_select_day(self.cal_selected_day + 7 * delta),
            CalMode::Day => self.cal_select_day(self.cal_selected_day + delta),
        }
    }

    pub(crate) fn cal_set_mode(&mut self, mode: CalMode) {
        if self.settings.cal_mode != mode {
            self.settings.cal_mode = mode;
            self.save_settings();
        }
        self.cal_select_day(self.cal_selected_day);
        if mode != CalMode::Month {
            self.cal_scroll_pending.set(true);
        }
    }

    pub(crate) fn cal_go_today(&mut self) {
        self.cal_select_day(today_days());
        self.cal_scroll_pending.set(true);
    }

    fn cal_title(&self) -> String {
        let d = self.cal_selected_day;
        match self.settings.cal_mode {
            CalMode::Month => month_title(self.cal_year, self.cal_month),
            CalMode::Week => {
                let mon = monday_of(d);
                let (y1, m1, d1) = civil_from_days(mon);
                let (y2, m2, d2) = civil_from_days(mon + 6);
                if m1 == m2 {
                    format!("{} {}–{}, {}", short_month(m1), d1, d2, y1)
                } else if y1 == y2 {
                    format!(
                        "{} {} – {} {}, {}",
                        short_month(m1),
                        d1,
                        short_month(m2),
                        d2,
                        y1
                    )
                } else {
                    format!(
                        "{} {}, {} – {} {}, {}",
                        short_month(m1),
                        d1,
                        y1,
                        short_month(m2),
                        d2,
                        y2
                    )
                }
            }
            CalMode::Day => format_day_label(d),
        }
    }

    /// Open the editor for a new event on `day`, optionally at `start_secs` into the day.
    pub(crate) fn cal_open_new(&mut self, day: i64, start_secs: Option<i64>) {
        let mut form = CalForm::new_for_day(day);
        if let Some(s) = start_secs {
            form.start_time = format_hm(s);
            form.end_time = format_hm((s + 3600).min(86400 - 60));
        }
        form.calendar_id = if self.cal_visible(&self.selected_calendar) {
            self.selected_calendar.clone()
        } else {
            self.calendars
                .iter()
                .find(|c| self.cal_visible(&c.id))
                .map(|c| c.id.clone())
                .unwrap_or_else(|| self.selected_calendar.clone())
        };
        self.cal_form = form;
        self.cal_select_day(day);
        self.show_event_editor = true;
        self.focus_request = Some(FieldId::CalTitle);
    }

    fn cal_open_edit(&mut self, ev: &CalendarEvent, cal_id: &str) {
        let tzid = ev.tzid.clone();
        let local = rustbird_calendar::tz::local_tzid();
        let cv = |e: i64| {
            if ev.all_day {
                return e;
            }
            tzid.as_deref()
                .or(local.as_deref())
                .and_then(|z| rustbird_calendar::tz::utc_to_local(z, e))
                .unwrap_or(e)
        };
        let start_naive = cv(ev.start);
        let end_naive = if ev.end <= ev.start {
            start_naive + 3600
        } else {
            cv(ev.end)
        };
        self.cal_form = CalForm {
            title: ev.summary.clone(),
            date: format_ymd(start_naive.div_euclid(86400)),
            start_time: format_hm(start_naive),
            end_time: format_hm(end_naive),
            location: ev.location.clone(),
            description: ev.description.clone(),
            all_day: ev.all_day,
            freq: ev
                .rrule
                .as_deref()
                .and_then(|r| r.split(';').find_map(|p| p.strip_prefix("FREQ=")))
                .unwrap_or("")
                .to_string(),
            error: String::new(),
            editing_uid: Some(ev.uid.clone()),
            calendar_id: cal_id.to_string(),
            orig_calendar: Some(cal_id.to_string()),
            orig_rrule: ev.rrule.clone(),
            tzid,
            reminder: ev
                .reminder_minutes
                .map(|m| m.to_string())
                .unwrap_or_default(),
        };
        self.show_event_editor = true;
        self.blur_fields();
    }

    pub(crate) fn cal_submit_form(&mut self) {
        let f = self.cal_form.clone();
        if f.title.trim().is_empty() {
            self.cal_form.error = "Enter a title.".into();
            return;
        }
        let Some(day_ts) = parse_ymd(f.date.trim()) else {
            self.cal_form.error = "Date must be YYYY-MM-DD.".into();
            return;
        };
        let conv_tz = f.tzid.clone().or_else(rustbird_calendar::tz::local_tzid);
        let to_utc = |naive: i64| {
            conv_tz
                .as_deref()
                .and_then(|z| rustbird_calendar::tz::local_to_utc(z, naive))
                .unwrap_or(naive)
        };
        let (start, end) = if f.all_day {
            (day_ts, day_ts + 86400)
        } else {
            let Some(st) = parse_hm(&f.start_time) else {
                self.cal_form.error = "Start time must be HH:MM.".into();
                return;
            };
            let start_naive = day_ts + st;
            let end_naive = if f.end_time.trim().is_empty() {
                start_naive + 3600
            } else {
                let Some(et) = parse_hm(&f.end_time) else {
                    self.cal_form.error = "End time must be HH:MM.".into();
                    return;
                };
                // An end at or before the start rolls over past midnight.
                let mut e = day_ts + et;
                if e <= start_naive {
                    e += 86400;
                }
                e
            };
            (to_utc(start_naive), to_utc(end_naive))
        };
        // Keep the original RRULE (COUNT/UNTIL/BYDAY…) when the frequency is unchanged.
        let orig_freq = f
            .orig_rrule
            .as_deref()
            .and_then(|r| r.split(';').find_map(|p| p.strip_prefix("FREQ=")))
            .unwrap_or("");
        let rrule = if f.freq.is_empty() {
            None
        } else if f.freq == orig_freq {
            f.orig_rrule.clone()
        } else {
            Some(format!("FREQ={}", f.freq))
        };
        let reminder_minutes = if f.reminder.trim().is_empty() {
            None
        } else {
            match f.reminder.trim().parse::<i64>() {
                Ok(m) => Some(m),
                Err(_) => {
                    self.cal_form.error = "Reminder must be a number of minutes.".into();
                    return;
                }
            }
        };
        let uid = f.editing_uid.clone().unwrap_or_else(|| {
            format!(
                "rustbird-{}-{}",
                start,
                rustbird_calendar::slugify(&f.title)
            )
        });
        let ev = CalendarEvent {
            uid: uid.clone(),
            summary: f.title.trim().to_string(),
            description: f.description.trim().to_string(),
            location: f.location.trim().to_string(),
            start,
            end,
            all_day: f.all_day,
            rrule,
            tzid: f.tzid.clone(),
            reminder_minutes,
        };
        let target = if self.calendars.iter().any(|c| c.id == f.calendar_id) {
            f.calendar_id.clone()
        } else {
            self.selected_calendar.clone()
        };
        if self.cal_is_mirrored(&target)
            || f.orig_calendar
                .as_deref()
                .is_some_and(|o| o != target && self.cal_is_mirrored(o))
        {
            self.cal_form.error =
                "This calendar is read-only (synced from CalDAV). Create a local calendar to edit events."
                    .into();
            return;
        }
        if let Some(orig) = f.orig_calendar.as_deref().filter(|o| *o != target) {
            let orig = orig.to_string();
            if let Some(cal) = self.calendars.iter_mut().find(|c| c.id == orig) {
                cal.events.retain(|e| e.uid != uid);
            }
            self.save_calendar(&orig);
        }
        if let Some(cal) = self.calendars.iter_mut().find(|c| c.id == target) {
            match cal.events.iter_mut().find(|e| e.uid == uid) {
                Some(existing) => *existing = ev,
                None => cal.events.push(ev),
            }
        }
        self.save_calendar(&target);
        self.set_status(if f.editing_uid.is_some() {
            format!("Event updated: {}", f.title.trim())
        } else {
            format!("Event created: {}", f.title.trim())
        });
        self.cal_select_day(day_ts.div_euclid(86400));
        self.show_event_editor = false;
        self.blur_fields();
    }

    fn cal_delete_event(&mut self, cal_id: &str, uid: &str) {
        if self.cal_is_mirrored(cal_id) {
            self.set_status("Calendar is read-only (synced from CalDAV); event not deleted.");
            return;
        }
        if let Some(cal) = self.calendars.iter_mut().find(|c| c.id == cal_id) {
            cal.events.retain(|e| e.uid != uid);
        }
        self.save_calendar(cal_id);
        self.show_event_editor = false;
        self.blur_fields();
        self.set_status("Event deleted");
    }

    pub(crate) fn cal_add_task(&mut self) {
        let title = self.task_title.trim().to_string();
        if title.is_empty() {
            return;
        }
        let due_day = if self.task_due.trim().is_empty() {
            self.cal_selected_day
        } else {
            match parse_ymd(self.task_due.trim()) {
                Some(d) => d,
                None => {
                    self.set_status("Task due date must be YYYY-MM-DD.");
                    return;
                }
            }
        };
        let target = self.selected_calendar.clone();
        if self.cal_is_mirrored(&target) {
            self.set_status("Calendar is read-only (synced from CalDAV); task not added.");
            return;
        }
        let uid = format!(
            "rustbird-task-{}-{}",
            due_day * 86400,
            rustbird_calendar::slugify(&title)
        );
        let task = CalendarTask {
            uid: uid.clone(),
            summary: title.clone(),
            description: String::new(),
            due: Some(due_day * 86400),
            all_day: true,
            completed: false,
            priority: None,
        };
        if let Some(cal) = self.calendars.iter_mut().find(|c| c.id == target) {
            match cal.tasks.iter_mut().find(|t| t.uid == uid) {
                Some(existing) => *existing = task,
                None => cal.tasks.push(task),
            }
        }
        self.save_calendar(&target);
        self.task_title.clear();
        self.set_status(format!("Task added: {}", title));
    }

    pub(crate) fn cal_toggle_task(&mut self, cal_id: &str, uid: &str) {
        if self.cal_is_mirrored(cal_id) {
            self.set_status("Calendar is read-only (synced from CalDAV); task not changed.");
            return;
        }
        let mut done = false;
        if let Some(cal) = self.calendars.iter_mut().find(|c| c.id == cal_id) {
            if let Some(t) = cal.tasks.iter_mut().find(|t| t.uid == uid) {
                t.completed = !t.completed;
                done = t.completed;
            }
        }
        self.save_calendar(cal_id);
        self.set_status(if done {
            "Task completed"
        } else {
            "Task reopened"
        });
    }

    pub(crate) fn cal_delete_task(&mut self, cal_id: &str, uid: &str) {
        if self.cal_is_mirrored(cal_id) {
            self.set_status("Calendar is read-only (synced from CalDAV); task not deleted.");
            return;
        }
        if let Some(cal) = self.calendars.iter_mut().find(|c| c.id == cal_id) {
            cal.tasks.retain(|t| t.uid != uid);
        }
        self.save_calendar(cal_id);
        self.set_status("Task deleted");
    }

    /// Fire desktop notifications for VALARM reminders that became due in
    /// the last five minutes (each occurrence once).
    pub(crate) fn cal_check_reminders(&mut self, now: i64) {
        let mut due: Vec<(String, String, String)> = Vec::new();
        for cal in &self.calendars {
            if !self.cal_visible(&cal.id) {
                continue;
            }
            for ev in &cal.events {
                let Some(mins) = ev.reminder_minutes else {
                    continue;
                };
                let lead = mins * 60;
                let from = now - 3600;
                let to = now + 86400 + lead.max(0);
                for occ in ev.occurrences_between(from, to) {
                    if reminder_trigger_due(occ, mins, now) {
                        let key = format!("{}:{}:{}", cal.id, ev.uid, occ);
                        if !self.reminded.contains(&key) {
                            let when = date_friendly(Some(occ));
                            let body = if when.is_empty() {
                                ev.summary.clone()
                            } else {
                                format!("{} — {}", ev.summary, when)
                            };
                            due.push((key, "Rustbird — Reminder".to_string(), body));
                        }
                    }
                }
            }
        }
        if self.reminded.len() > 500 {
            self.reminded.clear();
        }
        for (key, title, body) in due {
            self.reminded.insert(key);
            post_new_mail_notification(&title, &body);
            self.set_status(format!("Reminder: {}", body));
        }
    }

    pub(crate) fn cal_create_calendar(&mut self) {
        let name = self.cal_new_name.trim().to_string();
        if name.is_empty() {
            return;
        }
        let cal = CalendarStore::new(&self.profile_dir).create(&name);
        let id = cal.id.clone();
        self.reload_calendars();
        self.selected_calendar = id;
        self.cal_new_name.clear();
        self.blur_fields();
        self.set_status(format!("Calendar created: {}", name));
    }

    fn cal_import(&mut self, id: &str, cx: &mut Context<Self>) {
        let profile_dir = self.profile_dir.clone();
        let id = id.to_string();
        run_async_dialog(
            cx,
            move || -> Result<Option<usize>, String> {
                let Some(path) = rfd::FileDialog::new()
                    .add_filter("iCalendar", &["ics"])
                    .pick_file()
                else {
                    return Ok(None);
                };
                let text =
                    std::fs::read_to_string(&path).map_err(|e| format!("Read failed: {}", e))?;
                CalendarStore::new(&profile_dir)
                    .import_into(&id, &text)
                    .map(Some)
                    .map_err(|e| format!("Import failed: {}", e))
            },
            |app, result, _cx| match result {
                Ok(Some(n)) => {
                    app.reload_calendars();
                    app.set_status(format!("Imported {} events", n));
                }
                Ok(None) => {}
                Err(e) => app.set_status(e),
            },
        );
    }

    fn cal_export(&mut self, id: &str, cx: &mut Context<Self>) {
        let profile_dir = self.profile_dir.clone();
        let id = id.to_string();
        run_async_dialog(
            cx,
            move || -> Result<Option<std::path::PathBuf>, String> {
                let text = CalendarStore::new(&profile_dir)
                    .export(&id)
                    .map_err(|e| format!("Export failed: {}", e))?;
                let Some(path) = rfd::FileDialog::new()
                    .set_file_name(format!("{}.ics", id))
                    .save_file()
                else {
                    return Ok(None);
                };
                std::fs::write(&path, text).map_err(|e| format!("Export failed: {}", e))?;
                Ok(Some(path))
            },
            |app, result, _cx| match result {
                Ok(Some(path)) => app.set_status(format!("Exported to {}", path.display())),
                Ok(None) => {}
                Err(e) => app.set_status(e),
            },
        );
    }

    fn toggle_calendar_visible(&mut self, id: &str) {
        if let Some(pos) = self.settings.hidden_calendars.iter().position(|h| h == id) {
            self.settings.hidden_calendars.remove(pos);
        } else {
            self.settings.hidden_calendars.push(id.to_string());
        }
        self.save_settings();
    }

    /// Calendar-view keyboard shortcuts (no text field focused).
    pub(crate) fn cal_handle_key(&mut self, key: &str) -> bool {
        match key {
            "left" | "j" | "p" => self.cal_navigate(-1),
            "right" | "k" => self.cal_navigate(1),
            "t" => self.cal_go_today(),
            "m" => self.cal_set_mode(CalMode::Month),
            "w" => self.cal_set_mode(CalMode::Week),
            "d" => self.cal_set_mode(CalMode::Day),
            "n" | "c" => self.cal_open_new(self.cal_selected_day, Some(9 * 3600)),
            _ => return false,
        }
        true
    }

    // ------------------------------------------------------------- render
    pub(crate) fn calendar_view(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let main = match self.settings.cal_mode {
            CalMode::Month => self.cal_month_view(cx),
            CalMode::Week => {
                let mon = monday_of(self.cal_selected_day);
                self.cal_time_view((0..7).map(|i| mon + i).collect(), cx)
            }
            CalMode::Day => self.cal_time_view(vec![self.cal_selected_day], cx),
        };
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .bg(p.surface)
            .child(self.cal_sidebar(cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(self.cal_header(cx))
                    .child(main),
            )
            .into_any_element()
    }

    fn cal_header(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let mode = self.settings.cal_mode;
        let mut seg = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .p(px(3.0))
            .rounded_lg()
            .bg(p.soft);
        for (m, label, id) in [
            (CalMode::Day, "Day", "cal-mode-day"),
            (CalMode::Week, "Week", "cal-mode-week"),
            (CalMode::Month, "Month", "cal-mode-month"),
        ] {
            let active = m == mode;
            let mut b = div()
                .id(id)
                .px(px(14.0))
                .py(px(5.0))
                .rounded_md()
                .text_sm()
                .cursor_pointer()
                .text_color(if active { p.fg } else { p.muted })
                .on_click(cx.listener(move |app, _ev, _w, cx| {
                    app.cal_set_mode(m);
                    cx.notify();
                }))
                .child(label);
            if active {
                b = b.bg(p.surface).font_weight(FontWeight::MEDIUM).shadow_sm();
            } else {
                b = b.hover(|s| s.text_color(p.fg));
            }
            seg = seg.child(b);
        }
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(20.0))
            .h(px(60.0))
            .flex_none()
            .border_b_1()
            .border_color(p.border)
            .child(self.button(
                "cal-today",
                "Today",
                BtnStyle::Normal,
                true,
                cx,
                |app, _cx| app.cal_go_today(),
            ))
            .child(self.icon_button(
                "cal-prev",
                KitIcon::ChevronLeft,
                "Previous",
                true,
                cx,
                |app, _cx| app.cal_navigate(-1),
            ))
            .child(self.icon_button(
                "cal-next",
                KitIcon::ChevronRight,
                "Next",
                true,
                cx,
                |app, _cx| app.cal_navigate(1),
            ))
            .child(
                div()
                    .pl(px(6.0))
                    .text_xl()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child(self.cal_title()),
            )
            .child(div().flex_1())
            .child(seg)
            .into_any_element()
    }

    fn cal_sidebar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let today = today_days();
        let selected = self.cal_selected_day;
        // Week highlighted in the mini month while in Week mode.
        let week = (self.settings.cal_mode == CalMode::Week).then(|| monday_of(selected));

        // ---- mini month
        let month_first = days_from_civil(self.cal_year, self.cal_month, 1);
        let grid_start = monday_of(month_first);
        let busy: std::collections::HashSet<i64> = {
            let occs = self.cal_occurrences(grid_start, grid_start + 42);
            let mut set = std::collections::HashSet::new();
            for o in &occs {
                let first = o.start.div_euclid(86400).max(grid_start);
                let last_excl = if o.end > o.start {
                    (o.end - 1).div_euclid(86400) + 1
                } else {
                    o.start.div_euclid(86400) + 1
                }
                .min(grid_start + 42);
                for d in first..last_excl {
                    set.insert(d);
                }
            }
            for cal in &self.calendars {
                if !self.cal_visible(&cal.id) {
                    continue;
                }
                for t in &cal.tasks {
                    if t.completed {
                        continue;
                    }
                    if let Some(due) = t.due {
                        let d = due.div_euclid(86400);
                        if d >= grid_start && d < grid_start + 42 {
                            set.insert(d);
                        }
                    }
                }
            }
            set
        };
        let mut mini = div().flex().flex_col().gap(px(2.0));
        let mut head = div().flex().flex_row();
        for w in WEEKDAYS {
            head = head.child(
                div()
                    .flex_1()
                    .text_center()
                    .text_xs()
                    .text_color(p.faint)
                    .child(&w[..1]),
            );
        }
        mini = mini.child(head);
        for row in 0..6 {
            let mut r = div().flex().flex_row();
            if let Some(mon) = week {
                if grid_start + row * 7 == mon {
                    r = r.rounded_md().bg(p.accent.opacity(0.08));
                }
            }
            for col in 0..7 {
                let day = grid_start + row * 7 + col;
                let (_, m, dom) = civil_from_days(day);
                let in_month = m == self.cal_month;
                let is_sel = day == selected && week.is_none();
                let is_today = day == today;
                let mut num = div()
                    .w(px(26.0))
                    .h(px(26.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .text_xs()
                    .child(dom.to_string());
                num = if is_today {
                    num.bg(p.accent)
                        .text_color(p.accent_fg)
                        .font_weight(FontWeight::SEMIBOLD)
                } else if is_sel {
                    num.bg(p.accent.opacity(0.15))
                        .text_color(p.accent)
                        .font_weight(FontWeight::SEMIBOLD)
                } else if in_month {
                    num.text_color(p.fg)
                } else {
                    num.text_color(p.faint)
                };
                let dot = div()
                    .w(px(4.0))
                    .h(px(4.0))
                    .rounded_full()
                    .when(busy.contains(&day) && !is_today, |d| {
                        d.bg(p.muted.opacity(0.7))
                    });
                r = r.child(
                    div()
                        .id(SharedString::from(format!("mini-{}", day)))
                        .flex_1()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(1.0))
                        .py(px(1.0))
                        .cursor_pointer()
                        .rounded_md()
                        .hover(|s| s.bg(p.hover))
                        .on_click(cx.listener(move |app, _ev, _w, cx| {
                            app.cal_select_day(day);
                            app.cal_scroll_pending.set(true);
                            cx.notify();
                        }))
                        .child(num)
                        .child(dot),
                );
            }
            mini = mini.child(r);
        }

        // ---- calendar list
        let mut list = div().flex().flex_col().gap(px(2.0));
        for (idx, cal) in self.calendars.iter().enumerate() {
            let color = cal_color(idx);
            let visible = self.cal_visible(&cal.id);
            let is_default = cal.id == self.selected_calendar;
            let (vid, sid, iid, eid) = (
                cal.id.clone(),
                cal.id.clone(),
                cal.id.clone(),
                cal.id.clone(),
            );
            let group = SharedString::from(format!("calrow-{}", cal.id));
            let check = div()
                .id(SharedString::from(format!("cal-vis-{}", cal.id)))
                .w(px(16.0))
                .h(px(16.0))
                .flex_none()
                .rounded(px(4.0))
                .border_2()
                .border_color(color)
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(visible, |d| {
                    d.bg(color).child(
                        Icon::new(KitIcon::Check)
                            .size(px(12.0))
                            .text_color(gpui::white()),
                    )
                })
                .on_click(cx.listener(move |app, _ev, _w, cx| {
                    app.toggle_calendar_visible(&vid);
                    cx.notify();
                }));
            let actions = div()
                .flex()
                .flex_row()
                .opacity(0.0)
                .group_hover(group.clone(), |s| s.opacity(1.0))
                .child(
                    Button::new(SharedString::from(format!("cal-imp-{}", cal.id)))
                        .ghost()
                        .xsmall()
                        .icon(Icon::new(KitIcon::Upload))
                        .tooltip("Import .ics into this calendar")
                        .on_click(cx.listener(move |app, _ev, _w, cx| {
                            app.cal_import(&iid, cx);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("cal-exp-{}", cal.id)))
                        .ghost()
                        .xsmall()
                        .icon(Icon::new(KitIcon::Download))
                        .tooltip("Export as .ics")
                        .on_click(cx.listener(move |app, _ev, _w, cx| {
                            app.cal_export(&eid, cx);
                            cx.notify();
                        })),
                );
            list = list.child(
                div()
                    .id(SharedString::from(format!("cal-row-{}", cal.id)))
                    .group(group)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(8.0))
                    .h(px(32.0))
                    .rounded_md()
                    .hover(|s| s.bg(p.hover))
                    .when(is_default, |d| d.bg(p.soft))
                    .child(check)
                    .child(
                        div()
                            .id(SharedString::from(format!("cal-name-{}", cal.id)))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .cursor_pointer()
                            .text_color(if visible { p.fg } else { p.muted })
                            .when(is_default, |d| d.font_weight(FontWeight::MEDIUM))
                            .on_click(cx.listener(move |app, _ev, _w, cx| {
                                app.selected_calendar = sid.clone();
                                cx.notify();
                            }))
                            .child(cal.name.clone()),
                    )
                    .child(actions),
            );
        }

        // ---- tasks (VTODO) across visible calendars
        let mut all_tasks: Vec<(String, CalendarTask, Hsla)> = Vec::new();
        for (idx, cal) in self.calendars.iter().enumerate() {
            if !self.cal_visible(&cal.id) {
                continue;
            }
            for t in &cal.tasks {
                all_tasks.push((cal.id.clone(), t.clone(), cal_color(idx)));
            }
        }
        all_tasks
            .sort_by_key(|(_, t, _)| (t.completed, t.due.unwrap_or(i64::MAX), t.summary.clone()));
        let mut task_rows = div().flex().flex_col().gap(px(2.0));
        for (cal_id, t, color) in all_tasks {
            let cid = cal_id.clone();
            let uid = t.uid.clone();
            let did = cal_id.clone();
            let duid = t.uid.clone();
            let due_label = t
                .due
                .map(|d| format_ymd(d.div_euclid(86400)))
                .unwrap_or_default();
            let group = SharedString::from(format!("taskrow-{}-{}", cal_id, t.uid));
            let check = div()
                .id(SharedString::from(format!(
                    "task-check-{}-{}",
                    cal_id, t.uid
                )))
                .w(px(16.0))
                .h(px(16.0))
                .flex_none()
                .rounded(px(4.0))
                .border_2()
                .border_color(color)
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(t.completed, |d| {
                    d.bg(color).child(
                        Icon::new(KitIcon::Check)
                            .size(px(12.0))
                            .text_color(gpui::white()),
                    )
                })
                .on_click(cx.listener(move |app, _ev, _w, cx| {
                    app.cal_toggle_task(&cid, &uid);
                    cx.notify();
                }));
            task_rows = task_rows.child(
                div()
                    .id(SharedString::from(format!("task-row-{}-{}", cal_id, t.uid)))
                    .group(group.clone())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded_md()
                    .hover(|s| s.bg(p.hover))
                    .child(check)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_sm()
                                    .text_color(if t.completed { p.muted } else { p.fg })
                                    .child(t.summary.clone()),
                            )
                            .when(!due_label.is_empty(), |d| {
                                d.child(
                                    div().text_xs().text_color(p.faint).child(due_label.clone()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .opacity(0.0)
                            .group_hover(group, |s| s.opacity(1.0))
                            .child(
                                Button::new(SharedString::from(format!(
                                    "task-del-{}-{}",
                                    cal_id, t.uid
                                )))
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(KitIcon::X))
                                .tooltip("Delete task")
                                .on_click(cx.listener(
                                    move |app, _ev, _w, cx| {
                                        app.cal_delete_task(&did, &duid);
                                        cx.notify();
                                    },
                                )),
                            ),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .w(px(256.0))
            .flex_none()
            .h_full()
            .bg(p.sidebar)
            .border_r_1()
            .border_color(p.border)
            .child(
                div()
                    .px(px(16.0))
                    .h(px(60.0))
                    .flex()
                    .items_center()
                    .flex_none()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        Button::new("cal-new-event")
                            .primary()
                            .w_full()
                            .icon(Icon::new(KitIcon::Plus))
                            .label("New event")
                            .on_click(cx.listener(|app, _ev, _w, cx| {
                                app.cal_open_new(app.cal_selected_day, Some(9 * 3600));
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("cal-sidebar-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .px(px(12.0))
                    .py(px(14.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .pl(px(6.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.fg)
                                            .child(month_title(self.cal_year, self.cal_month)),
                                    )
                                    .child(
                                        Button::new("mini-prev")
                                            .ghost()
                                            .xsmall()
                                            .icon(Icon::new(KitIcon::ChevronLeft))
                                            .on_click(cx.listener(|app, _ev, _w, cx| {
                                                app.cal_shift_month(-1);
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("mini-next")
                                            .ghost()
                                            .xsmall()
                                            .icon(Icon::new(KitIcon::ChevronRight))
                                            .on_click(cx.listener(|app, _ev, _w, cx| {
                                                app.cal_shift_month(1);
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(mini),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .px(px(6.0))
                                    .pb(px(2.0))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.muted)
                                    .child("MY CALENDARS"),
                            )
                            .child(list)
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .pt(px(6.0))
                                    .child(self.text_input(
                                        FieldId::CalNewName,
                                        "cal-new-name",
                                        false,
                                        cx,
                                    ))
                                    .child(self.icon_button(
                                        "cal-new-cal",
                                        KitIcon::Plus,
                                        "Add calendar",
                                        !self.cal_new_name.trim().is_empty(),
                                        cx,
                                        |app, _cx| app.cal_create_calendar(),
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .px(px(6.0))
                                    .pb(px(2.0))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.muted)
                                    .child("TASKS"),
                            )
                            .child(task_rows)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .pt(px(6.0))
                                    .child(self.text_input(
                                        FieldId::TaskTitle,
                                        "task-title",
                                        false,
                                        cx,
                                    ))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .child(div().flex_1().min_w_0().child(self.text_input(
                                                FieldId::TaskDue,
                                                "task-due",
                                                false,
                                                cx,
                                            )))
                                            .child(self.icon_button(
                                                "task-add",
                                                KitIcon::Plus,
                                                "Add task",
                                                !self.task_title.trim().is_empty(),
                                                cx,
                                                |app, _cx| app.cal_add_task(),
                                            )),
                                    ),
                            ),
                    ),
            )
            .child(
                div()
                    .px(px(16.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_color(p.border)
                    .text_xs()
                    .text_color(p.faint)
                    .child("T today · ←/→ navigate · D/W/M view · N new"),
            )
            .into_any_element()
    }

    /// A compact event pill used in month cells and the all-day lane.
    fn event_pill(
        &self,
        o: &Occurrence,
        key: String,
        show_time: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        let ev = o.event.clone();
        let cal_id = o.cal_id.clone();
        let filled = o.event.all_day || o.end - o.start >= 86400;
        let mut pill = div()
            .id(SharedString::from(key))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .h(px(20.0))
            .px(px(6.0))
            .rounded(px(4.0))
            .text_xs()
            .overflow_hidden()
            .cursor_pointer()
            .on_click(cx.listener(move |app, _ev: &ClickEvent, _w, cx| {
                cx.stop_propagation();
                app.cal_open_edit(&ev, &cal_id);
                cx.notify();
            }));
        if filled {
            pill = pill
                .bg(o.color.opacity(0.2))
                .text_color(p.fg)
                .hover(|s| s.bg(o.color.opacity(0.3)))
                .child(
                    div()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(o.event.summary.clone()),
                );
        } else {
            pill = pill
                .hover(|s| s.bg(p.hover))
                .text_color(p.fg)
                .child(
                    div()
                        .w(px(7.0))
                        .h(px(7.0))
                        .flex_none()
                        .rounded_full()
                        .bg(o.color),
                )
                .when(show_time, |d| {
                    d.child(
                        div()
                            .flex_none()
                            .text_color(p.muted)
                            .child(format_hm(o.start)),
                    )
                })
                .child(div().truncate().child(o.event.summary.clone()));
        }
        pill.into_any_element()
    }

    fn cal_month_view(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let today = today_days();
        let month_first = days_from_civil(self.cal_year, self.cal_month, 1);
        let grid_start = monday_of(month_first);
        let last = month_first
            + rustbird_calendar::days_in_month(self.cal_year, self.cal_month) as i64
            - 1;
        let weeks = ((last - grid_start) / 7 + 1).max(5);
        let occs = self.cal_occurrences(grid_start, grid_start + weeks * 7);
        const MAX_PILLS: usize = 3;

        let mut head = div()
            .flex()
            .flex_row()
            .flex_none()
            .border_b_1()
            .border_color(p.border);
        for (i, w) in WEEKDAYS.iter().enumerate() {
            head = head.child(
                div()
                    .flex_1()
                    .py(px(8.0))
                    .px(px(10.0))
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if i >= 5 { p.faint } else { p.muted })
                    .child(w.to_uppercase()),
            );
        }
        let mut grid = div().flex().flex_col().flex_1().min_h_0();
        for row in 0..weeks {
            let mut r = div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                .border_b_1()
                .border_color(p.border);
            for col in 0..7 {
                let day = grid_start + row * 7 + col;
                let (_, m, dom) = civil_from_days(day);
                let in_month = m == self.cal_month;
                let is_today = day == today;
                let is_sel = day == self.cal_selected_day;
                let day_occs: Vec<&Occurrence> =
                    occs.iter().filter(|o| Self::occ_on_day(o, day)).collect();
                let label = if dom == 1 {
                    format!("{} {}", short_month(m), dom)
                } else {
                    dom.to_string()
                };
                let num = div()
                    .id(SharedString::from(format!("cal-num-{}", day)))
                    .h(px(24.0))
                    .min_w(px(24.0))
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .text_sm()
                    .cursor_pointer()
                    .when(is_today, |d| {
                        d.bg(p.accent)
                            .text_color(p.accent_fg)
                            .font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!is_today, |d| {
                        d.text_color(if in_month { p.fg } else { p.faint })
                            .hover(|s| s.bg(p.hover))
                    })
                    .on_click(cx.listener(move |app, _ev: &ClickEvent, _w, cx| {
                        cx.stop_propagation();
                        app.cal_select_day(day);
                        app.cal_set_mode(CalMode::Day);
                        cx.notify();
                    }))
                    .child(label);
                let mut cell = div()
                    .id(SharedString::from(format!("cal-cell-{}", day)))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .p(px(4.0))
                    .overflow_hidden()
                    .when(col > 0, |d| d.border_l_1().border_color(p.border))
                    .when(!in_month || col >= 5, |d| d.bg(p.soft.opacity(0.45)))
                    .when(is_sel, |d| d.bg(p.accent.opacity(0.06)))
                    .on_click(cx.listener(move |app, ev: &ClickEvent, _w, cx| {
                        if ev.click_count() >= 2 {
                            app.cal_open_new(day, Some(9 * 3600));
                        } else {
                            app.cal_select_day(day);
                        }
                        cx.notify();
                    }))
                    .child(div().flex().flex_row().child(num));
                for (i, o) in day_occs.iter().take(MAX_PILLS).enumerate() {
                    cell = cell.child(self.event_pill(
                        o,
                        format!("mp-{}-{}-{}", day, i, o.event.uid),
                        true,
                        cx,
                    ));
                }
                if day_occs.len() > MAX_PILLS {
                    let more = day_occs.len() - MAX_PILLS;
                    cell = cell.child(
                        div()
                            .id(SharedString::from(format!("cal-more-{}", day)))
                            .px(px(6.0))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.muted)
                            .cursor_pointer()
                            .hover(|s| s.text_color(p.fg))
                            .on_click(cx.listener(move |app, _ev: &ClickEvent, _w, cx| {
                                cx.stop_propagation();
                                app.cal_select_day(day);
                                app.cal_set_mode(CalMode::Day);
                                cx.notify();
                            }))
                            .child(format!("+{} more", more)),
                    );
                }
                r = r.child(cell);
            }
            grid = grid.child(r);
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(head)
            .child(grid)
            .into_any_element()
    }

    fn cal_time_view(&self, days: Vec<i64>, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let today = today_days();
        let first = days[0];
        let n = days.len() as i64;
        let occs = self.cal_occurrences(first, first + n);
        const GUTTER: f32 = 64.0;

        if self.cal_scroll_pending.replace(false) {
            // Start the day at 07:00, or an hour before "now" when later.
            let now_h = (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
                .rem_euclid(86400))
                / 3600;
            let target = if days.contains(&today) && now_h - 2 > 7 {
                (now_h - 2).min(16)
            } else {
                7
            };
            self.cal_scroll
                .set_offset(point(px(0.0), px(-(target as f32) * HOUR_H)));
        }

        // ---- day headers
        let mut head = div()
            .flex()
            .flex_row()
            .flex_none()
            .border_b_1()
            .border_color(p.border)
            .child(div().w(px(GUTTER)).flex_none());
        for &day in &days {
            let (_, _, dom) = civil_from_days(day);
            let wd = WEEKDAYS[((weekday_from_days(day) + 6) % 7) as usize];
            let is_today = day == today;
            head = head.child(
                div()
                    .id(SharedString::from(format!("cal-dh-{}", day)))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(10.0))
                    .py(px(8.0))
                    .border_l_1()
                    .border_color(p.border)
                    .cursor_pointer()
                    .on_click(cx.listener(move |app, _ev, _w, cx| {
                        app.cal_select_day(day);
                        app.cal_set_mode(CalMode::Day);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if is_today { p.accent } else { p.muted })
                            .child(wd.to_uppercase()),
                    )
                    .child(
                        div()
                            .w(px(30.0))
                            .h(px(30.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .text_lg()
                            .when(is_today, |d| {
                                d.bg(p.accent)
                                    .text_color(p.accent_fg)
                                    .font_weight(FontWeight::SEMIBOLD)
                            })
                            .when(!is_today, |d| d.text_color(p.fg))
                            .child(dom.to_string()),
                    ),
            );
        }

        // ---- all-day lane
        let all_day: Vec<&Occurrence> = occs
            .iter()
            .filter(|o| o.event.all_day || o.end - o.start >= 86400)
            .collect();
        let mut allday_row = div()
            .flex()
            .flex_row()
            .flex_none()
            .border_b_1()
            .border_color(p.border)
            .child(
                div()
                    .w(px(GUTTER))
                    .flex_none()
                    .px(px(8.0))
                    .py(px(6.0))
                    .text_xs()
                    .text_color(p.faint)
                    .child("all-day"),
            );
        for &day in &days {
            let mut col = div()
                .id(SharedString::from(format!("cal-ad-{}", day)))
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .p(px(3.0))
                .min_h(px(28.0))
                .border_l_1()
                .border_color(p.border)
                .on_click(cx.listener(move |app, ev: &ClickEvent, _w, cx| {
                    if ev.click_count() >= 2 {
                        app.cal_open_new(day, None);
                        app.cal_form.all_day = true;
                        cx.notify();
                    }
                }));
            for (i, o) in all_day
                .iter()
                .filter(|o| Self::occ_on_day(o, day))
                .enumerate()
            {
                col = col.child(self.event_pill(
                    o,
                    format!("ad-{}-{}-{}", day, i, o.event.uid),
                    false,
                    cx,
                ));
            }
            allday_row = allday_row.child(col);
        }

        // ---- time grid
        let mut gutter = div().w(px(GUTTER)).flex_none().flex().flex_col();
        for h in 0..24 {
            gutter = gutter.child(
                div()
                    .h(px(HOUR_H))
                    .flex_none()
                    .pr(px(8.0))
                    .flex()
                    .justify_end()
                    .child(
                        div()
                            .mt(px(-7.0))
                            .text_xs()
                            .text_color(p.faint)
                            .child(if h == 0 { String::new() } else { hour_label(h) }),
                    ),
            );
        }
        let now_secs = {
            let utc = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            rustbird_calendar::tz::local_tzid()
                .and_then(|z| rustbird_calendar::tz::utc_to_local(&z, utc))
                .unwrap_or(utc)
        };
        let mut cols = div().flex().flex_row().flex_1().min_w_0();
        for &day in &days {
            let mut col = div()
                .relative()
                .flex_1()
                .min_w_0()
                .h(px(24.0 * HOUR_H))
                .border_l_1()
                .border_color(p.border);
            for h in 0..24i64 {
                col = col.child(
                    div()
                        .id(SharedString::from(format!("slot-{}-{}", day, h)))
                        .h(px(HOUR_H))
                        .border_b_1()
                        .border_color(p.border.opacity(0.6))
                        .hover(|s| s.bg(p.hover.opacity(0.5)))
                        .on_click(cx.listener(move |app, _ev, _w, cx| {
                            app.cal_open_new(day, Some(h * 3600));
                            cx.notify();
                        })),
                );
            }
            // Timed events clipped to this day, laid out in lanes.
            let (dfrom, dto) = (day * 86400, day * 86400 + 86400);
            let mut timed: Vec<&Occurrence> = occs
                .iter()
                .filter(|o| {
                    !(o.event.all_day || o.end - o.start >= 86400) && Self::occ_on_day(o, day)
                })
                .collect();
            timed.sort_by_key(|o| (o.start.max(dfrom), -(o.end)));
            let spans: Vec<(i64, i64)> = timed
                .iter()
                .map(|o| {
                    let s = o.start.max(dfrom);
                    // Minimum visual height of 30 minutes for layout.
                    (s, o.end.min(dto).max(s + 1800))
                })
                .collect();
            let lanes = layout_lanes(&spans);
            for (i, o) in timed.iter().enumerate() {
                let (s, e) = spans[i];
                let (lane, count) = lanes[i];
                let top = (s - dfrom) as f32 / 3600.0 * HOUR_H;
                let height = ((e - s) as f32 / 3600.0 * HOUR_H - 2.0).max(18.0);
                let compact = height < 40.0;
                let ev = o.event.clone();
                let cal_id = o.cal_id.clone();
                let time = format!("{} – {}", format_hm(o.start), format_hm(o.end));
                let mut block = div()
                    .id(SharedString::from(format!(
                        "tb-{}-{}-{}",
                        day, i, o.event.uid
                    )))
                    .absolute()
                    .top(px(top + 1.0))
                    .h(px(height))
                    .left(relative(lane as f32 / count as f32))
                    .w(relative(1.0 / count as f32))
                    .pl(px(2.0))
                    .pr(px(4.0))
                    .child(
                        div()
                            .size_full()
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .rounded_md()
                            .border_l_3()
                            .border_color(o.color)
                            .bg(o.color.opacity(0.18))
                            .hover(|s| s.bg(o.color.opacity(0.28)))
                            .px(px(6.0))
                            .py(px(if compact { 1.0 } else { 4.0 }))
                            .text_xs()
                            .text_color(p.fg)
                            .cursor_pointer()
                            .when(compact, |d| {
                                d.child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .gap_1()
                                        .child(
                                            div()
                                                .truncate()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(o.event.summary.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_color(p.muted)
                                                .child(format_hm(o.start)),
                                        ),
                                )
                            })
                            .when(!compact, |d| {
                                let mut d = d
                                    .child(
                                        div()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(o.event.summary.clone()),
                                    )
                                    .child(
                                        div().truncate().text_color(p.muted).child(time.clone()),
                                    );
                                if !o.event.location.is_empty() {
                                    d = d.child(
                                        div()
                                            .truncate()
                                            .text_color(p.muted)
                                            .child(o.event.location.clone()),
                                    );
                                }
                                d
                            }),
                    )
                    .on_click(cx.listener(move |app, _ev: &ClickEvent, _w, cx| {
                        cx.stop_propagation();
                        app.cal_open_edit(&ev, &cal_id);
                        cx.notify();
                    }));
                if o.event.rrule.is_some() && !compact {
                    block = block.child(
                        div().absolute().top(px(4.0)).right(px(8.0)).child(
                            Icon::new(KitIcon::Repeat)
                                .size(px(11.0))
                                .text_color(p.muted),
                        ),
                    );
                }
                col = col.child(block);
            }
            if day == today {
                let top = (now_secs.rem_euclid(86400)) as f32 / 3600.0 * HOUR_H;
                col = col.child(
                    div()
                        .absolute()
                        .top(px(top - 1.0))
                        .left_0()
                        .right_0()
                        .h(px(2.0))
                        .bg(p.danger)
                        .child(
                            div()
                                .absolute()
                                .left(px(-5.0))
                                .top(px(-4.0))
                                .w(px(10.0))
                                .h(px(10.0))
                                .rounded_full()
                                .bg(p.danger),
                        ),
                );
            }
            cols = cols.child(col);
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(head)
            .child(allday_row)
            .child(
                div()
                    .id("cal-time-scroll")
                    .track_scroll(&self.cal_scroll)
                    .overflow_y_scroll()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .pt(px(8.0))
                            .child(gutter)
                            .child(cols),
                    ),
            )
            .into_any_element()
    }

    // --------------------------------------------------------- event editor
    pub(crate) fn event_editor_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let f = &self.cal_form;
        let editing = f.editing_uid.is_some();
        let labeled = |label: &str, input: gpui::AnyElement| {
            div()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.muted)
                        .child(label.to_string()),
                )
                .child(input)
                .into_any_element()
        };

        let mut cal_row = div().flex().flex_row().flex_wrap().gap_1();
        for (idx, cal) in self.calendars.iter().enumerate() {
            let active = cal.id == f.calendar_id;
            let cid = cal.id.clone();
            let color = cal_color(idx);
            cal_row = cal_row.child(
                div()
                    .id(SharedString::from(format!("ed-cal-{}", cal.id)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded_full()
                    .border_1()
                    .text_sm()
                    .cursor_pointer()
                    .border_color(if active { color } else { p.border })
                    .when(active, |d| d.bg(color.opacity(0.14)))
                    .when(!active, |d| d.hover(|s| s.bg(p.hover)))
                    .on_click(cx.listener(move |app, _ev, _w, cx| {
                        app.cal_form.calendar_id = cid.clone();
                        cx.notify();
                    }))
                    .child(div().w(px(8.0)).h(px(8.0)).rounded_full().bg(color))
                    .child(cal.name.clone()),
            );
        }

        let mut freq_row = div().flex().flex_row().flex_wrap().gap_1();
        for (i, (fv, label)) in [
            ("", "Does not repeat"),
            ("DAILY", "Daily"),
            ("WEEKLY", "Weekly"),
            ("MONTHLY", "Monthly"),
            ("YEARLY", "Yearly"),
        ]
        .iter()
        .enumerate()
        {
            let v = fv.to_string();
            freq_row = freq_row.child(self.chip(
                SharedString::from(format!("ed-freq-{}", i)),
                label,
                f.freq == *fv,
                cx,
                move |app, _cx| app.cal_form.freq = v.clone(),
            ));
        }

        let mut when = div().flex().flex_row().gap_3().child(labeled(
            "Date",
            self.text_input(FieldId::CalDate, "ed-date", false, cx),
        ));
        if !f.all_day {
            when = when
                .child(labeled(
                    "Start",
                    self.text_input(FieldId::CalStart, "ed-start", false, cx),
                ))
                .child(labeled(
                    "End",
                    self.text_input(FieldId::CalEnd, "ed-end", false, cx),
                ));
        }

        let mut body = div()
            .flex()
            .flex_col()
            .gap_4()
            .p_5()
            .child(labeled(
                "Title",
                self.text_input(FieldId::CalTitle, "ed-title", false, cx),
            ))
            .child(labeled("Calendar", cal_row.into_any_element()))
            .child(when)
            .child(self.toggle_row(
                "ed-allday",
                "All-day event",
                "",
                f.all_day,
                cx,
                |app, _cx| app.cal_form.all_day = !app.cal_form.all_day,
            ))
            .child(labeled("Repeat", freq_row.into_any_element()))
            .child(labeled(
                "Reminder",
                self.text_input(FieldId::CalReminder, "ed-reminder", false, cx),
            ))
            .child(labeled(
                "Location",
                self.text_input(FieldId::CalLocation, "ed-loc", false, cx),
            ))
            .child(labeled(
                "Notes",
                self.text_input(FieldId::CalDesc, "ed-desc", false, cx),
            ));
        if !f.error.is_empty() {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .rounded_md()
                    .bg(p.danger_bg)
                    .px(px(12.0))
                    .py(px(8.0))
                    .text_sm()
                    .text_color(p.danger)
                    .child(Icon::new(KitIcon::CircleAlert).text_color(p.danger))
                    .child(f.error.clone()),
            );
        }
        let mut footer = div().flex().flex_row().items_center().gap_2().pt(px(4.0));
        if editing {
            let uid = f.editing_uid.clone().unwrap_or_default();
            let cal = f
                .orig_calendar
                .clone()
                .unwrap_or_else(|| f.calendar_id.clone());
            footer = footer.child(Self::action_button(
                "ed-delete",
                KitIcon::Trash,
                "Delete",
                BtnStyle::Danger,
                true,
                cx,
                move |app, _cx| app.cal_delete_event(&cal, &uid),
            ));
            if f.orig_rrule.is_some() {
                footer = footer.child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child("Changes apply to every occurrence"),
                );
            }
        }
        footer = footer
            .child(div().flex_1())
            .child(self.button(
                "ed-cancel",
                "Cancel",
                BtnStyle::Normal,
                true,
                cx,
                |app, _cx| {
                    app.show_event_editor = false;
                    app.blur_fields();
                },
            ))
            .child(self.button(
                "ed-save",
                if editing { "Save" } else { "Create event" },
                BtnStyle::Primary,
                true,
                cx,
                |app, _cx| app.cal_submit_form(),
            ));
        body = body.child(footer);
        self.overlay_shell(
            if editing { "Edit event" } else { "New event" },
            580.0,
            680.0,
            cx,
            body.into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reminder_window() {
        let occ = 1_000_000i64;
        // 15 minutes before: fires at occ - 900.
        assert!(reminder_trigger_due(occ, 15, occ - 900));
        assert!(reminder_trigger_due(occ, 15, occ - 900 + 299));
        assert!(!reminder_trigger_due(occ, 15, occ - 900 - 1));
        assert!(!reminder_trigger_due(occ, 15, occ - 900 + 301));
        // At start (0 minutes) and after-start (negative minutes).
        assert!(reminder_trigger_due(occ, 0, occ));
        assert!(reminder_trigger_due(occ, -10, occ + 600));
        assert!(!reminder_trigger_due(occ, -10, occ + 599));
    }

    #[test]
    fn lanes_for_overlaps() {
        // a:9-10, b:9:30-11, c:10-10:30 (fits under a), d:12-13 (own cluster)
        let h = 3600;
        let spans = [
            (9 * h, 10 * h),
            (9 * h + 1800, 11 * h),
            (10 * h, 10 * h + 1800),
            (12 * h, 13 * h),
        ];
        let l = layout_lanes(&spans);
        assert_eq!(l, vec![(0, 2), (1, 2), (0, 2), (0, 1)]);
        assert!(layout_lanes(&[]).is_empty());
    }

    #[test]
    fn monday_and_titles() {
        // 2026-12-15 is a Tuesday.
        let d = days_from_civil(2026, 12, 15);
        assert_eq!(monday_of(d), days_from_civil(2026, 12, 14));
        assert_eq!(
            monday_of(days_from_civil(2026, 12, 14)),
            days_from_civil(2026, 12, 14)
        );
        assert_eq!(
            monday_of(days_from_civil(2026, 12, 20)),
            days_from_civil(2026, 12, 14)
        );
        assert_eq!(month_title(2026, 12), "December 2026");
    }
}
