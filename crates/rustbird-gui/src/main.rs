// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// UI behaviour modelled on Mozilla Thunderbird's mail tab (XUL mail
// tab / jsaccount) (MPL-2.0); see NOTICE.

//! Rustbird GUI: a Thunderbird-style desktop mail client built with GPUI
//! (Zed's GPU-accelerated UI framework) on top of the same
//! rustbird-core/mime/store/proto crates as the CLI.
//!
//! Layout mirrors a modern desktop mail client: toolbar on top, folder
//! pane left, message list centre, reading pane right, status bar bottom.
//! Compose, address book, and account settings are modal overlays.

mod calendar_view;
mod compose;

// GPUI Kit re-exports GPUI at its root; aliasing it as `gpui` keeps every
// existing `gpui::` path (and GPUI macro output) resolving to Kit's GPUI.
extern crate gpui_kit as gpui;

use calendar_view::CalMode;
use compose::*;
use gpui::{
    canvas, div, hsla, img, point, prelude::FluentBuilder, px, rgb, size, App, AppContext, Bounds,
    Context, Entity, FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit, ParentElement,
    PathBuilder, Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    StyledImage, Subscription, TaskExt, Window, WindowAppearance, WindowBounds, WindowOptions,
};
use gpui_kit::assets::IconName as KitIcon;
use gpui_kit::component::{
    avatar::Avatar,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    switch::Switch,
    theme::{Theme, ThemeMode},
    ActiveTheme, Disableable, Icon, Sizable, TitleBar,
};
use rustbird_app::backup::{
    backup_needs_key, backup_open_bytes, backup_seal_opaque, random_filename,
    write_profile_env, BACKUP_FILES,
};
use rustbird_app::sync::{CalendarSync, SyncEvent, SyncOptions};
use rustbird_app::thunderbird;
use rustbird_calendar::{imip, CalendarEvent, CalendarStore, CalendarTask, StoredCalendar};
use rustbird_core::*;
use rustbird_media::{html_view, pdf, remote_images, signature};
use rustbird_store::{Store, ThunderbirdMigration};
use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver};
use std::thread;
use std::time::Duration;

/// Application icon, embedded and served as `icons/icon.png` (see `AppAssets`).
/// In-app icon at display size (128px): the 1024px master stays only
/// as the source for `.icns`, not as a decoded GPU texture.
const APP_ICON: &[u8] = include_bytes!("../assets/icon-small.png");

/// Asset source: GPUI Kit's bundled assets plus the application icon.
struct AppAssets;

impl gpui::AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if path == "icons/icon.png" {
            return Ok(Some(std::borrow::Cow::Borrowed(APP_ICON)));
        }
        gpui_kit::assets::AllAssets.load(path)
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::AllAssets.list(path)?;
        if path.is_empty() || path == "icons" {
            paths.push(SharedString::from("icons/icon.png"));
        }
        Ok(paths)
    }
}

/// The application icon as a rounded square of `size_px` pixels.
fn app_icon(id: &'static str, size_px: f32, radius_px: f32) -> gpui::Stateful<gpui::Img> {
    img("icons/icon.png")
        .id(id)
        .w(px(size_px))
        .h(px(size_px))
        .rounded(px(radius_px))
        .object_fit(ObjectFit::Cover)
}

// ------------------------------------------------------------------ palette
/// Theme-aware colours, resolved from the active GPUI Kit theme each render
/// (system light/dark included) instead of hardcoded hex values.
#[derive(Clone, Copy)]
struct Palette {
    fg: Hsla,
    muted: Hsla,
    faint: Hsla,
    border: Hsla,
    sidebar: Hsla,
    hover: Hsla,
    danger: Hsla,
    danger_bg: Hsla,
    accent: Hsla,
    accent_fg: Hsla,
    surface: Hsla,
    soft: Hsla,
}

fn palette(cx: &App) -> Palette {
    let t = cx.theme();
    Palette {
        fg: t.foreground,
        muted: t.muted_foreground,
        faint: t.muted_foreground.opacity(0.65),
        border: t.border,
        sidebar: t.sidebar,
        hover: t.list_hover,
        danger: t.danger,
        danger_bg: t.danger.opacity(0.12),
        accent: t.primary,
        accent_fg: t.primary_foreground,
        surface: t.background,
        soft: t.muted,
    }
}

fn folder_icon(name: &str) -> KitIcon {
    if let Some(sp) = special_folder(name) {
        return match sp {
            SpecialFolder::Inbox => KitIcon::Inbox,
            SpecialFolder::Sent => KitIcon::Send,
            SpecialFolder::Drafts => KitIcon::PenLine,
            SpecialFolder::Trash => KitIcon::Trash,
            SpecialFolder::Junk => KitIcon::MailWarning,
            SpecialFolder::Archive => KitIcon::Archive,
            SpecialFolder::Outbox => KitIcon::Clock,
        };
    }
    let n = name.to_lowercase();
    if n.contains("inbox") {
        KitIcon::Inbox
    } else if n.contains("sent") || n.contains("enviado") {
        KitIcon::Send
    } else if n.contains("draft") || n.contains("rascunho") {
        KitIcon::PenLine
    } else if n.contains("trash") || n.contains("lixo") {
        KitIcon::Trash
    } else if n.contains("junk") || n.contains("spam") {
        KitIcon::MailWarning
    } else if n.contains("archive") || n.contains("arquivo") {
        KitIcon::Archive
    } else if n.contains("outbox") || n.contains("saída") {
        KitIcon::Clock
    } else {
        KitIcon::Folder
    }
}
/// "Tue 16 Dec 09:30–10:30" for the invitation bar.
fn invite_when(start: i64, end: i64, all_day: bool) -> String {
    let day = |ts: i64| {
        let f = rustbird_mime::format_date(ts);
        let t: Vec<&str> = f.split(' ').collect();
        (
            format!("{} {} {}", t[0].trim_end_matches(','), t[1], t[2]),
            t.get(4)
                .map(|s| s.get(..5).unwrap_or(s).to_string())
                .unwrap_or_default(),
        )
    };
    let (sd, st) = day(start);
    if all_day {
        return sd;
    }
    let (ed, et) = day(end);
    if sd == ed {
        format!("{} {}–{}", sd, st, et)
    } else {
        format!("{} {} – {} {}", sd, st, ed, et)
    }
}
fn fmt_size(n: u64) -> String {
    if n < 1024 {
        format!("{} B", n)
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    }
}

#[derive(Clone, Default)]
struct FolderInfo {
    name: String,
    unread: usize,
    total: usize,
}

/// Result of the deferred startup load (folders, inbox metas, calendars),
/// computed on a background thread so the first frame isn't blocked on it.
struct StartupData {
    folder: String,
    folders: Vec<FolderInfo>,
    metas: Vec<MessageMeta>,
    calendars: Vec<StoredCalendar>,
    migration: ThunderbirdMigration,
    signatures_added: usize,
}

/// Background startup load: the selected folder's metas first (its
/// folder stats derive from them, no second directory scan), then the
/// remaining folders' stats and all calendars. Spawned from `main`
/// before platform construction so the scan overlaps AppKit/Metal
/// startup instead of starting only after the first window build.
fn spawn_startup_load(store: Store, profile_dir: PathBuf, folder: String) -> Receiver<StartupData> {
    let (tx, rx) = channel();
    thread::spawn(move || {
        // Bring over Thunderbird's saved PDF signatures first: this is quick
        // and independent of the (potentially large) mail migration below.
        let signatures_added = if signature::signatures_migration_done(&profile_dir) {
            0
        } else {
            signature::import_thunderbird_signatures(&profile_dir)
        };
        // Bring over any leftover Thunderbird mail into Parquet before the
        // first folder listing, so replaced Thunderbird data shows up at once.
        let migration = store.migrate_thunderbird().unwrap_or_default();
        let metas = store.list_messages(&folder).unwrap_or_default();
        let sel_total = metas.len();
        let sel_unread = metas.iter().filter(|m| m.is_unread()).count();
        let folders = store
            .list_folders()
            .unwrap_or_default()
            .iter()
            .map(|n| {
                let (total, unread) = if n == &folder {
                    (sel_total, sel_unread)
                } else {
                    store.folder_stats(n).unwrap_or((0, 0))
                };
                FolderInfo {
                    name: n.clone(),
                    unread,
                    total,
                }
            })
            .collect();
        let cal_store = CalendarStore::new(&profile_dir);
        let mut calendars = cal_store.list();
        if calendars.is_empty() {
            calendars = vec![cal_store.ensure_default()];
        }
        let _ = tx.send(StartupData {
            folder,
            folders,
            metas,
            calendars,
            migration,
            signatures_added,
        });
    });
    rx
}

#[derive(Clone, Copy, PartialEq)]
enum ComposeAction {
    Send,
    Draft,
    Later,
}

#[derive(Default, Clone)]
struct AccountForm {
    email: String,
    name: String,
    imap_host: String,
    imap_user: String,
    imap_sec: Security,
    pop3_host: String,
    pop3_user: String,
    pop3_sec: Security,
    smtp_host: String,
    smtp_user: String,
    smtp_sec: Security,
    password_env: String,
    password_keychain: String,
    password: String,
    oauth_client_id: String,
    oauth_secret_env: String,
    exclude_folders: String,
    signature: String,
    error: String,
}

/// OAuth provider implied by the form's servers: Microsoft-hosted
/// (office365 / outlook.com) -> Microsoft, anything else -> Google.
fn form_oauth_provider(f: &AccountForm) -> OAuthProvider {
    let host = [&f.imap_host, &f.smtp_host, &f.pop3_host]
        .into_iter()
        .map(|h| h.trim())
        .find(|h| !h.is_empty())
        .unwrap_or("");
    OAuthProvider::for_host(host.rsplit_once(':').map_or(host, |(h, _)| h))
}

fn endpoint(hostport: &str, default_port: u16) -> (String, u16) {
    let s = hostport.trim();
    match s.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            (h.trim().to_string(), p.parse().unwrap_or(default_port))
        }
        _ => (s.to_string(), default_port),
    }
}

fn server_from(
    hostport: &str,
    user: &str,
    sec: Security,
    default_port: u16,
    pw_env: &str,
) -> Option<ServerConfig> {
    if hostport.trim().is_empty() {
        return None;
    }
    let (host, port) = endpoint(hostport, default_port);
    Some(ServerConfig {
        host,
        port,
        security: sec,
        username: user.trim().to_string(),
        password_env: if pw_env.trim().is_empty() {
            None
        } else {
            Some(pw_env.trim().to_string())
        },
        password_keychain: None,
        oauth: None,
    })
}

/// Signature from the single-line account field: literal `\n` =
/// line break, blank field = no signature.
fn sig_from_form(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.replace("\\n", "\n"))
    }
}

/// Load <profile>/.env into the process environment for keys that are not
/// already set. Restored backup passwords are written there so they work
/// after a restart.
fn load_profile_env(profile_dir: &Path) {
    rustbird_app::backup::load_profile_env(profile_dir);
}
fn today_days() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let local_naive = rustbird_calendar::tz::local_tzid()
        .and_then(|z| rustbird_calendar::tz::utc_to_local(&z, now))
        .unwrap_or(now);
    local_naive.div_euclid(86400)
}

fn format_ymd(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{:04}-{:02}-{:02}", y, m, d)
}

fn format_day_label(days: i64) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (y, m, d) = civil_from_days(days);
    format!(
        "{}, {} {} {}",
        DAYS[weekday_from_days(days)],
        d,
        MONTHS[(m.clamp(1, 12) - 1) as usize],
        y
    )
}

fn parse_hm(s: &str) -> Option<i64> {
    let (h, m) = s.trim().split_once(':')?;
    let h: i64 = h.parse().ok()?;
    let m: i64 = m.parse().ok()?;
    if (0..24).contains(&h) && (0..60).contains(&m) {
        Some(h * 3600 + m * 60)
    } else {
        None
    }
}

fn format_hm(ts: i64) -> String {
    let tod = ts.rem_euclid(86400);
    format!("{:02}:{:02}", tod / 3600, (tod % 3600) / 60)
}

#[derive(Clone)]
struct CalForm {
    title: String,
    date: String,
    start_time: String,
    end_time: String,
    location: String,
    description: String,
    all_day: bool,
    /// "", "DAILY", "WEEKLY", "MONTHLY", "YEARLY"
    freq: String,
    error: String,
    editing_uid: Option<String>,
    /// Calendar the event is saved into.
    calendar_id: String,
    /// Calendar the edited event came from (moves between calendars).
    orig_calendar: Option<String>,
    /// Full RRULE of the edited event, kept when the frequency is unchanged.
    orig_rrule: Option<String>,
    /// IANA zone of the edited event, if any; editor wall times are in
    /// this zone (or the system local zone for new events).
    tzid: Option<String>,
    /// Reminder minutes before start (blank = none).
    reminder: String,
}

impl CalForm {
    fn new_for_day(day: i64) -> CalForm {
        CalForm {
            title: String::new(),
            date: format_ymd(day),
            start_time: "09:00".into(),
            end_time: "10:00".into(),
            location: String::new(),
            description: String::new(),
            all_day: false,
            freq: String::new(),
            error: String::new(),
            editing_uid: None,
            calendar_id: String::new(),
            orig_calendar: None,
            orig_rrule: None,
            tzid: None,
            reminder: String::new(),
        }
    }
}
/// Message-list date: time for today, weekday within the last week,
/// "Dec 3" within the year, ISO date otherwise.
fn date_friendly(ts: Option<i64>) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let Some(t) = ts else { return String::new() };
    let day = t.div_euclid(86400);
    let today = today_days();
    if day == today {
        return format_hm(t);
    }
    if day < today && today - day < 7 {
        return DAYS[weekday_from_days(day)].to_string();
    }
    let (y, m, d) = civil_from_days(day);
    if y == civil_from_days(today).0 {
        format!("{} {}", MONTHS[(m.clamp(1, 12) - 1) as usize], d)
    } else {
        format!("{:04}-{:02}-{:02}", y, m, d)
    }
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Approximate advance width of a character, in ems (proportional-font
/// model used only to bound display lines to the pane width).
fn char_em(c: char) -> f32 {
    match c {
        ' ' => 0.30,
        'i' | 'l' | 'j' | 't' | 'f' | '.' | ',' | ':' | ';' | '\'' | '!' | '|' | '(' | ')'
        | '[' | ']' | '{' | '}' => 0.32,
        'W' | 'M' | '@' => 0.88,
        'A'..='Z' => 0.68,
        '0'..='9' => 0.55,
        c if (c as u32) >= 0x2E80 => 1.0,
        _ => 0.52,
    }
}

/// Wrap one display line to `max_em` ems: soft-break at whitespace when
/// possible, hard-break overlong tokens (URLs, base64). GPUI text in this
/// flex/scroll layout does not reliably wrap on its own, so the reading
/// pane wraps by measured pane width instead. Tabs expand to 4 spaces.
fn wrap_line(line: &str, max_em: f32) -> Vec<String> {
    let mut expanded = String::with_capacity(line.len());
    for c in line.chars() {
        if c == '\t' {
            expanded.push_str("    ");
        } else {
            expanded.push(c);
        }
    }
    let chars: Vec<char> = expanded.chars().collect();
    if chars.iter().map(|&c| char_em(c)).sum::<f32>() <= max_em {
        return vec![expanded];
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let mut width = 0.0f32;
        let mut end = start;
        while end < chars.len() {
            let w = char_em(chars[end]);
            if width + w > max_em && end > start {
                break;
            }
            width += w;
            end += 1;
        }
        if end == chars.len() {
            out.push(chars[start..].iter().collect());
            break;
        }
        let mut brk = None;
        for i in (start + 1..end).rev() {
            if chars[i].is_whitespace() && chars[start..i].iter().any(|c| !c.is_whitespace()) {
                brk = Some(i);
                break;
            }
        }
        match brk {
            Some(i) => {
                out.push(chars[start..i].iter().collect());
                start = i + 1;
                while start < chars.len() && chars[start] == ' ' {
                    start += 1;
                }
            }
            None => {
                out.push(chars[start..end].iter().collect());
                start = end;
            }
        }
    }
    if out.is_empty() {
        vec![String::new()]
    } else {
        out
    }
}

/// Ellipsize `s` to fit `max_em` (char_em model), appending `…` when cut.
/// GPUI's `.truncate()` does not ellipsize inside `uniform_list` rows:
/// items are probed at max-content width to measure row height, and the
/// text-layout cache reuses those untruncated lines at paint time, so
/// overlong sender/subject text overflows the row and pushes the date
/// and marker icons off the pane edge.
fn ellipsize(s: &str, max_em: f32) -> String {
    if s.chars().map(char_em).sum::<f32>() <= max_em {
        return s.to_string();
    }
    let ellipsis_em = char_em('…');
    let mut out = String::new();
    let mut em = 0.0f32;
    for c in s.chars() {
        let w = char_em(c);
        if em + w + ellipsis_em > max_em {
            break;
        }
        out.push(c);
        em += w;
    }
    out.push('…');
    out
}

// --------------------------------------------------------------- text input
/// Every editable string in the UI. Keystrokes are routed here by the
/// root view's `on_key_down` handler (active field = last clicked input).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum FieldId {
    Search,
    ComposeTo,
    ComposeCc,
    ComposeBcc,
    ComposeSubject,
    ComposeBody,
    AddrSearch,
    ContactName,
    ContactEmail,
    ContactPhone,
    AcctName,
    AcctEmail,
    ImapHost,
    ImapUser,
    Pop3Host,
    Pop3User,
    SmtpHost,
    SmtpUser,
    PasswordEnv,
    OauthClientId,
    OauthSecretEnv,
    ExcludeFolders,
    AcctSignature,
    AcctPasswordKeychain,
    AcctPassword,
    BackupPassphrase,
    CalNewName,
    CalTitle,
    CalDate,
    CalStart,
    CalEnd,
    CalLocation,
    CalDesc,
    CalReminder,
    TaskTitle,
    TaskDue,
    PdfSigText,
}

impl FieldId {
    const SINGLE_LINE: [FieldId; 36] = [
        FieldId::Search,
        FieldId::ComposeTo,
        FieldId::ComposeCc,
        FieldId::ComposeBcc,
        FieldId::ComposeSubject,
        FieldId::AddrSearch,
        FieldId::ContactName,
        FieldId::ContactEmail,
        FieldId::ContactPhone,
        FieldId::AcctName,
        FieldId::AcctEmail,
        FieldId::ImapHost,
        FieldId::ImapUser,
        FieldId::Pop3Host,
        FieldId::Pop3User,
        FieldId::SmtpHost,
        FieldId::SmtpUser,
        FieldId::PasswordEnv,
        FieldId::OauthClientId,
        FieldId::OauthSecretEnv,
        FieldId::ExcludeFolders,
        FieldId::CalNewName,
        FieldId::CalTitle,
        FieldId::CalDate,
        FieldId::AcctSignature,
        FieldId::AcctPasswordKeychain,
        FieldId::AcctPassword,
        FieldId::BackupPassphrase,
        FieldId::CalStart,
        FieldId::CalEnd,
        FieldId::CalLocation,
        FieldId::CalDesc,
        FieldId::CalReminder,
        FieldId::TaskTitle,
        FieldId::TaskDue,
        FieldId::PdfSigText,
    ];

    fn placeholder(self) -> &'static str {
        match self {
            FieldId::Search => "Search this folder",
            FieldId::ComposeTo => "name@example.com, …",
            FieldId::ComposeBody => "Write your message…",
            FieldId::AddrSearch => "Search contacts",
            FieldId::ContactName => "Name",
            FieldId::ContactEmail => "Email",
            FieldId::ContactPhone => "Phone",
            FieldId::AcctEmail => "you@example.com",
            FieldId::ImapHost => "mail.example.com:993",
            FieldId::Pop3Host => "mail.example.com:995",
            FieldId::SmtpHost => "mail.example.com:465",
            FieldId::PasswordEnv => "e.g. MYMAIL_PW (never stored)",
            FieldId::OauthClientId => {
                "client ID (blank = GOOGLE_/MICROSOFT_OAUTH_CLIENT_ID env/.env)"
            }
            FieldId::OauthSecretEnv => {
                "secret env var (Google default GOOGLE_OAUTH_SECRET; Microsoft: blank)"
            }
            FieldId::ExcludeFolders => "[Gmail]/All Mail, Spam (comma-separated)",
            FieldId::AcctSignature => "signature text (\\n = line break, blank = none)",
            FieldId::AcctPasswordKeychain => "keychain account name (blank = use env var)",
            FieldId::AcctPassword => "password (stored only in macOS Keychain)",
            FieldId::BackupPassphrase => "separate key (not stored)",
            FieldId::CalNewName => "New calendar…",
            FieldId::CalTitle => "Add a title",
            FieldId::CalDate => "YYYY-MM-DD",
            FieldId::CalStart | FieldId::CalEnd => "HH:MM",
            FieldId::CalLocation => "Add a location",
            FieldId::CalDesc => "Add a description",
            FieldId::CalReminder => "Reminder minutes before (blank = none)",
            FieldId::TaskTitle => "New task…",
            FieldId::TaskDue => "Due YYYY-MM-DD",
            FieldId::PdfSigText => "Type your name",
            _ => "",
        }
    }

    fn is_compose(self) -> bool {
        matches!(
            self,
            FieldId::ComposeTo
                | FieldId::ComposeCc
                | FieldId::ComposeBcc
                | FieldId::ComposeSubject
                | FieldId::ComposeBody
        )
    }
}

/// Appearance preference: follow OS light/dark, or force one mode.
/// Persisted in settings.json; old files without the field default to System.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
enum ThemePref {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePref {
    fn resolve(self, appearance: WindowAppearance) -> ThemeMode {
        match self {
            ThemePref::System => ThemeMode::from(appearance),
            ThemePref::Light => ThemeMode::Light,
            ThemePref::Dark => ThemeMode::Dark,
        }
    }
}

/// Switch the kit theme to `mode`, re-apply the brand primary the reload
/// drops, and force/clear the native window-chrome appearance to match
/// (`None` = follow the OS, for the System preference).
fn apply_theme_mode(mode: ThemeMode, pref: ThemePref, cx: &mut App) {
    Theme::change(mode, None, cx);
    Theme::update(cx, |theme| {
        theme.primary = rgb(0x0060df).into();
        theme.button_primary = rgb(0x0060df).into();
        theme.button_primary_hover = rgb(0x0053c2).into();
        theme.button_primary_active = rgb(0x004bb0).into();
    });
    cx.set_window_appearance(match pref {
        ThemePref::System => None,
        ThemePref::Light => Some(WindowAppearance::Light),
        ThemePref::Dark => Some(WindowAppearance::Dark),
    });
}

/// GUI-only preferences, persisted as `<profile>/settings.json`.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct GuiSettings {
    /// Opening a message marks it read (Thunderbird default).
    mark_read_on_open: bool,
    /// Ask before deleting a message.
    confirm_delete: bool,
    /// Sync all accounts once when the app starts (Thunderbird default).
    #[serde(default = "default_junk_enabled")]
    auto_sync_on_startup: bool,
    /// Background sync: check every account for new messages every
    /// N minutes (Thunderbird's default is 10); 0 = off.
    #[serde(default = "default_sync_interval")]
    sync_interval_minutes: u32,
    /// Expand the HTML-source block in the reading pane by default.
    show_html_default: bool,
    /// Reading pane body view: false = render the HTML part when present
    /// (Thunderbird "Original HTML", default), true = always show the
    /// plain-text part ("Plain Text"). Plain-only mail is unaffected.
    #[serde(default)]
    body_as_plain_text: bool,
    /// Adaptive junk filter on new mail (see `rustbird_core::spam`).
    #[serde(default = "default_junk_enabled")]
    junk_filter_enabled: bool,
    /// Background IMAP IDLE watcher on INBOX (push-triggered sync).
    #[serde(default = "default_junk_enabled")]
    idle_watch_enabled: bool,
    /// Appearance: System (OS light/dark) or forced Light/Dark.
    #[serde(default)]
    theme: ThemePref,
    /// Last calendar layout (Month/Week/Day).
    #[serde(default)]
    cal_mode: CalMode,
    /// Calendar ids hidden from the calendar view.
    #[serde(default)]
    hidden_calendars: Vec<String>,
    /// Section shown at startup (last one used).
    #[serde(default)]
    view: AppView,
    /// Serve the MCP protocol over loopback HTTP for AI agents.
    #[serde(default)]
    mcp_enabled: bool,
    /// Loopback port for the MCP HTTP server (`mcp_port` in settings.json).
    #[serde(default = "default_mcp_port")]
    mcp_port: u16,
}

/// Top-level section shown in the main window (picked in the nav rail).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
enum AppView {
    #[default]
    Mail,
    Calendar,
}

/// Category selected in the Settings pane's left navigation.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum SettingsSection {
    #[default]
    General,
    Appearance,
    Junk,
    AgentAccess,
    Accounts,
    ProfileBackup,
}

impl SettingsSection {
    const ALL: [SettingsSection; 6] = [
        SettingsSection::General,
        SettingsSection::Appearance,
        SettingsSection::Junk,
        SettingsSection::AgentAccess,
        SettingsSection::Accounts,
        SettingsSection::ProfileBackup,
    ];

    fn label(self) -> &'static str {
        match self {
            SettingsSection::General => "General",
            SettingsSection::Appearance => "Appearance",
            SettingsSection::Junk => "Junk Filtering",
            SettingsSection::AgentAccess => "Agent Access",
            SettingsSection::Accounts => "Accounts",
            SettingsSection::ProfileBackup => "Profile & Backup",
        }
    }

    fn icon(self) -> KitIcon {
        match self {
            SettingsSection::General => KitIcon::Settings,
            SettingsSection::Appearance => KitIcon::Image,
            SettingsSection::Junk => KitIcon::ShieldCheck,
            SettingsSection::AgentAccess => KitIcon::Bot,
            SettingsSection::Accounts => KitIcon::Users,
            SettingsSection::ProfileBackup => KitIcon::Archive,
        }
    }
}

impl Default for GuiSettings {
    fn default() -> Self {
        Self {
            mark_read_on_open: true,
            confirm_delete: true,
            auto_sync_on_startup: true,
            sync_interval_minutes: 10,
            show_html_default: false,
            body_as_plain_text: false,
            junk_filter_enabled: true,
            idle_watch_enabled: true,
            theme: ThemePref::System,
            cal_mode: CalMode::Month,
            hidden_calendars: Vec::new(),
            view: AppView::Mail,
            mcp_enabled: false,
            mcp_port: default_mcp_port(),
        }
    }
}

fn default_mcp_port() -> u16 {
    rustbird_mcp::DEFAULT_HTTP_PORT
}

fn default_junk_enabled() -> bool {
    true
}

fn default_sync_interval() -> u32 {
    10
}

impl GuiSettings {
    fn load(profile_dir: &Path) -> Self {
        std::fs::read_to_string(profile_dir.join("settings.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self, profile_dir: &Path) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(profile_dir.join("settings.json"), s);
        }
    }
}

/// Result of a background job (sync / send / sign-in) delivered over
/// the `pending` channel. `new_mail` carries per-account new-message
/// counts from a sync; `notify` asks for a desktop notification when
/// they are non-zero (background syncs only — a manual Get Messages
/// stays quiet, like Thunderbird's biff).
struct PendingResult {
    text: String,
    new_mail: Vec<(String, usize)>,
    notify: bool,
}
/// Cached reading-pane rendering for one message: the body as display
/// HTML for the rich text view (sanitized HTML, or plain text converted),
/// the subject wrapped at one pane width, and the HTML source capped at
/// 64 KiB.
struct ReadingCache {
    folder: String,
    id: String,
    width_bucket: i32,
    body_html: SharedString,
    /// Remote images the HTML body would load (blocked until asked).
    remote_urls: std::sync::Arc<Vec<String>>,
    subject: SharedString,
    html: Option<SharedString>,
    html_truncated: bool,
    /// First `text/calendar` attachment parsed as an iTIP invitation.
    invitation: Option<imip::Invitation>,
    /// Local response recorded for it, if any.
    invite_partstat: Option<String>,
}

const HTML_SOURCE_CAP: usize = 64 * 1024;
/// Remote images loaded on request for one message.
struct RemoteImagesState {
    folder: String,
    id: String,
    total: usize,
    loading: bool,
    images: html_view::InlineImages,
    failed: usize,
}

/// Upper bound on inline (cid:) image bytes decoded for one message.
const INLINE_IMAGES_CAP: usize = 16 * 1024 * 1024;

/// Display HTML for a message body: sanitized HTML (with the message's
/// own `cid:` images inlined) when there is an HTML part, otherwise the
/// plain text converted.
fn build_body_html(
    store: &Store,
    msg: &Message,
    remote: Option<&html_view::InlineImages>,
    plain_text_only: bool,
) -> String {
    let Some(html) = html_view::select_html(msg.html_body.as_deref(), plain_text_only) else {
        return html_view::text_to_html(&msg.text_body);
    };
    let mut inline = html_view::InlineImages::new();
    let mut budget = INLINE_IMAGES_CAP;
    let referenced = html.to_ascii_lowercase();
    for (idx, att) in msg.attachments.iter().enumerate() {
        let Some(cid) = att.content_id.as_deref() else {
            continue;
        };
        let cid = cid.trim().trim_matches(['<', '>']).to_string();
        if !att.content_type.to_ascii_lowercase().starts_with("image/")
            || !referenced.contains(&format!("cid:{}", cid.to_ascii_lowercase()))
            || att.size() as usize > budget
        {
            continue;
        }
        let data = if att.is_lazy() {
            match store.read_attachment(&msg.folder, &msg.id, idx) {
                Ok(a) => a.data,
                Err(_) => continue,
            }
        } else {
            att.data.clone()
        };
        budget = budget.saturating_sub(data.len());
        inline.insert(cid, (att.content_type.to_ascii_lowercase(), data));
    }
    if let Some(remote) = remote {
        inline.extend(remote.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    html_view::display_html(html, &inline)
}

/// Decode `%XX` escapes (and `+` as space is NOT applied: RFC 6068).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Links the reading pane hands to the OS: web and a few safe schemes.
/// `file:`, `javascript:` and custom app schemes are never opened.
fn is_openable_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    ["http://", "https://", "tel:", "sms:", "webcal://"]
        .iter()
        .any(|p| lower.starts_with(p))
}

/// Background first-message load result: (folder, message id, read result).
type LoadedMessage = (String, String, Result<Message, String>);

/// Size of the freehand signature drawing canvas, in logical pixels.
const PDF_DRAW_W: f32 = 320.0;
const PDF_DRAW_H: f32 = 120.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PdfSigMode {
    Library,
    Type,
    Draw,
    Upload,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PdfDragKind {
    Move,
    Resize,
}

#[derive(Clone, Copy)]
struct PdfDrag {
    kind: PdfDragKind,
    start_x: f32,
    start_y: f32,
    start_rect: [f32; 4],
}

/// State of the in-app PDF signature editor (opened from a PDF attachment).
#[allow(dead_code)]
struct PdfEditorState {
    folder: String,
    message_id: String,
    attachment_idx: usize,
    filename: String,
    pdf_bytes: Vec<u8>,
    pages: Vec<pdf::RenderedPage>,
    page_idx: usize,
    preview_dir: PathBuf,
    selected_sig: Option<String>,
    sig_png: Option<Vec<u8>>,
    sig_dims: Option<(u32, u32)>,
    /// Normalized placement on the displayed page: `[u0, v0, u1, v1]`.
    placement: [f32; 4],
    mode: PdfSigMode,
    draw_strokes: Vec<Vec<(f32, f32)>>,
    drawing: bool,
    draw_bounds: Rc<Cell<Bounds<gpui::Pixels>>>,
    drag: Option<PdfDrag>,
    error: String,
}

/// Deterministic on-screen preview size for the current page (logical px).
fn pdf_preview_size(ed: &PdfEditorState) -> (f32, f32) {
    let geom = ed.pages[ed.page_idx].geometry;
    let max_w = 560.0f32;
    let max_h = 420.0f32;
    let scale = (max_w / geom.width.max(1.0))
        .min(max_h / geom.height.max(1.0))
        .max(0.01);
    (geom.width * scale, geom.height * scale)
}

/// Fit a normalized placement rectangle to the signature's aspect ratio,
/// keeping its center and width where possible.
fn pdf_fit_placement(
    rect: [f32; 4],
    sig_dims: (u32, u32),
    geom: &pdf::PageGeometry,
) -> [f32; 4] {
    let (sw, sh) = sig_dims;
    if sw == 0 || sh == 0 {
        return rect;
    }
    let ratio = sw as f32 / sh as f32;
    let mut du = (rect[2] - rect[0]).clamp(0.05, 0.9);
    let mut dv = du * geom.width / (geom.height * ratio);
    if dv > 0.9 {
        dv = 0.9;
        du = (dv * geom.height * ratio / geom.width).clamp(0.03, 0.9);
    }
    let cx = (rect[0] + rect[2]) * 0.5;
    let cy = (rect[1] + rect[3]) * 0.5;
    let u0 = (cx - du * 0.5).clamp(0.0, 1.0 - du);
    let v0 = (cy - dv * 0.5).clamp(0.0, 1.0 - dv);
    [u0, v0, u0 + du, v0 + dv]
}

fn pdf_safe_name(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "pdf".to_string()
    } else {
        out.chars().take(48).collect()
    }
}

struct RustbirdApp {
    profile_dir: PathBuf,
    store: Store,
    profile: Profile,
    address_book: AddressBook,
    folders: Vec<FolderInfo>,
    selected_folder: String,
    /// Saved searches shown as virtual folders in the folder pane.
    saved_searches: SavedSearches,
    /// Selected virtual folder id, if any (overrides `selected_folder`).
    selected_search: Option<String>,
    metas: Vec<MessageMeta>,
    selected_id: Option<String>,
    message: Option<Message>,
    search: String,
    status: String,
    compose: Option<ComposeState>,
    show_accounts: bool,
    /// Account id loaded in the Account Settings form (None = adding new).
    account_edit_id: Option<String>,
    /// True when Account Settings was opened from Settings: closing it
    /// returns to Settings instead of the main window.
    accounts_from_settings: bool,
    /// Which overlay was shown on the last render, so opening or switching
    /// an overlay scrolls it back to the top.
    overlay_prev: u8,
    backup_passphrase: String,
    show_addrbook: bool,
    show_about: bool,
    show_settings: bool,
    settings_section: SettingsSection,
    confirm_delete: bool,
    auto_sync_done: bool,
    /// ThemeMode currently applied by the renderer; None forces re-apply.
    applied_mode: Option<ThemeMode>,
    /// Dock badge label last set (None = cleared / not yet set).
    dock_badge: Option<String>,
    settings: GuiSettings,
    view: AppView,
    show_event_editor: bool,
    calendars: Vec<StoredCalendar>,
    selected_calendar: String,
    cal_year: i64,
    cal_month: u32,
    cal_selected_day: i64,
    cal_form: CalForm,
    cal_new_name: String,
    show_html_source: bool,
    account_form: AccountForm,
    addr_search: String,
    contact_name: String,
    contact_email: String,
    contact_phone: String,
    pending: Option<Receiver<PendingResult>>,
    pending_label: String,
    /// Generation of the background-sync timer loop; each restart
    /// bumps it and the previous loop exits on its next tick.
    sync_timer_gen: u64,
    /// Wrapped reading-pane paragraphs for the open message, rebuilt
    /// only when the message or pane width changes (not per frame).
    reading_cache: Option<ReadingCache>,
    /// mailto: link clicked in the reading pane (set from the link
    /// handler, which must be Send; consumed on the next render).
    pending_mailto: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// Remote images the user chose to load for the open message.
    remote: Option<RemoteImagesState>,
    /// Debounced-search generation + background result channel.
    search_gen: u64,
    search_rx: Option<Receiver<(u64, Vec<MessageMeta>)>>,
    idle_rx: Option<Receiver<()>>,
    /// Deferred startup load channel (see `start_startup_load`).
    startup_rx: Option<Receiver<StartupData>>,
    /// Background first-message load (startup/search applies): the
    /// reading-pane body is fetched off the UI thread so the list can
    /// paint before the parse/wrap work lands.
    message_rx: Option<Receiver<LoadedMessage>>,
    /// Set on the first render; the startup load is only applied
    /// after that, so the first frame presents (empty skeleton)
    /// without waiting for — or being repainted by — the data.
    first_frame_rendered: bool,
    next_frame_armed: bool,
    // GPUI state
    focus_handle: FocusHandle,
    /// Field whose kit input holds keyboard focus (refreshed each render).
    active_field: Option<FieldId>,
    /// Kit input state per single-line field; mirrored to/from the Strings.
    inputs: HashMap<FieldId, Entity<InputState>>,
    /// Multi-line compose body.
    body_input: Option<Entity<TextareaState>>,
    _input_subs: Vec<Subscription>,
    /// Focus this field's input on the next render (needs a Window).
    focus_request: Option<FieldId>,
    /// Move focus off any input on the next render.
    blur_request: bool,
    list_scroll: gpui::UniformListScrollHandle,
    folder_scroll: ScrollHandle,
    reading_scroll: ScrollHandle,
    overlay_scroll: ScrollHandle,
    account_scroll: ScrollHandle,
    cal_scroll: ScrollHandle,
    /// Scroll the week/day time grid to working hours on next render.
    cal_scroll_pending: std::cell::Cell<bool>,
    /// Running MCP HTTP server (Settings → Agent access), if enabled.
    mcp_server: Option<rustbird_mcp::HttpServer>,
    /// Saved PDF signature library (`<profile>/signatures.json`).
    signatures: Vec<signature::SavedSignature>,
    /// Open in-app PDF signature editor, if any.
    pdf_editor: Option<PdfEditorState>,
    /// Summary of Thunderbird account/identity migration done at startup.
    tb_accounts: thunderbird::AccountMigration,
    /// Text typed in the PDF signer's Type mode.
    pdf_sig_text: String,
    /// New-task form fields in the calendar sidebar.
    task_title: String,
    task_due: String,
    /// Occurrence keys already reminded (calendar VALARM notifications).
    reminded: std::collections::HashSet<String>,
    /// Last epoch second the reminder sweep ran.
    last_reminder_check: i64,
}

impl Focusable for RustbirdApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl RustbirdApp {
    fn new(
        profile_dir: PathBuf,
        cx: &mut Context<Self>,
        startup_rx: Option<Receiver<StartupData>>,
    ) -> RustbirdApp {
        load_profile_env(&profile_dir);
        let store = Store::new(profile_dir.join("Mail"));
        let _ = store.init();
        let mut profile = Profile::load(&profile_dir);
        // Bring over Thunderbird account identities/signatures/servers that
        // aren't configured yet (existing accounts keep their ids/settings).
        // One-time: deleting an imported account must not bring it back.
        let tb_accounts = if thunderbird::accounts_migration_done(&profile_dir) {
            thunderbird::AccountMigration::default()
        } else {
            let summary = thunderbird::migrate_accounts(&mut profile);
            if summary.profiles > 0 {
                thunderbird::mark_accounts_migration_done(&profile_dir);
            }
            summary
        };
        if tb_accounts.accounts_added > 0 || tb_accounts.signatures_filled > 0 {
            let _ = profile.save(&profile_dir);
        }
        let signatures = signature::load_signatures(&profile_dir);
        let saved_searches = SavedSearches::load(&profile_dir);
        let address_book = AddressBook::load(&profile_dir);
        let settings = GuiSettings::load(&profile_dir);
        let calendars = {
            let store = CalendarStore::new(&profile_dir);
            vec![store.ensure_default()]
        };
        let cal_selected_day = today_days();
        let (cal_year, cal_month, _) = civil_from_days(cal_selected_day);
        let selected_calendar = calendars
            .first()
            .map(|c| c.id.clone())
            .unwrap_or_else(|| "calendar".into());
        let cal_form = CalForm::new_for_day(cal_selected_day);
        let mut app = RustbirdApp {
            profile_dir,
            store,
            profile,
            address_book,
            folders: Vec::new(),
            selected_folder: FOLDER_INBOX.to_string(),
            saved_searches,
            selected_search: None,
            metas: Vec::new(),
            selected_id: None,
            message: None,
            search: String::new(),
            status: "Loading…".to_string(),
            compose: None,
            show_accounts: false,
            account_edit_id: None,
            accounts_from_settings: false,
            overlay_prev: 0,
            backup_passphrase: String::new(),
            show_addrbook: false,
            show_about: false,
            show_settings: false,
            settings_section: SettingsSection::default(),
            view: settings.view,
            show_event_editor: false,
            calendars,
            selected_calendar,
            cal_year,
            cal_month,
            cal_selected_day,
            cal_form,
            cal_new_name: String::new(),
            confirm_delete: false,
            auto_sync_done: false,
            settings,
            applied_mode: None,
            dock_badge: None,
            show_html_source: false,
            account_form: AccountForm {
                imap_sec: Security::Tls,
                pop3_sec: Security::Tls,
                smtp_sec: Security::StartTls,
                ..Default::default()
            },
            addr_search: String::new(),
            contact_name: String::new(),
            contact_email: String::new(),
            contact_phone: String::new(),
            pending: None,
            idle_rx: None,
            pending_label: String::new(),
            sync_timer_gen: 0,
            reading_cache: None,
            pending_mailto: Default::default(),
            remote: None,
            search_gen: 0,
            search_rx: None,
            startup_rx: None,
            message_rx: None,
            first_frame_rendered: false,
            next_frame_armed: false,
            focus_handle: cx.focus_handle(),
            active_field: None,
            inputs: HashMap::new(),
            body_input: None,
            _input_subs: Vec::new(),
            focus_request: None,
            blur_request: false,
            folder_scroll: ScrollHandle::new(),
            list_scroll: gpui::UniformListScrollHandle::new(),
            reading_scroll: ScrollHandle::new(),
            overlay_scroll: ScrollHandle::new(),
            account_scroll: ScrollHandle::new(),
            cal_scroll: ScrollHandle::new(),
            cal_scroll_pending: std::cell::Cell::new(true),
            mcp_server: None,
            signatures,
            pdf_editor: None,
            tb_accounts,
            pdf_sig_text: String::new(),
            task_title: String::new(),
            task_due: format_ymd(today_days()),
            reminded: std::collections::HashSet::new(),
            last_reminder_check: 0,
        };
        if app.settings.mcp_enabled {
            app.start_mcp();
        }
        app.start_startup_load(cx, startup_rx);
        app.restart_sync_timer(cx);
        app
    }

    /// Background startup load: folders+stats, the selected folder's metas
    /// and all calendars, off the UI thread so the first frame shows
    /// immediately. Results are applied in `poll_pending`.
    fn start_idle_watcher(&mut self) {
        if self.idle_rx.is_some() || !self.settings.idle_watch_enabled {
            return;
        }
        if !self.profile.accounts.iter().any(|a| a.imap.is_some()) {
            return;
        }
        let (tx, rx) = channel();
        let dir = self.profile_dir.clone();
        let profile = self.profile.clone();
        thread::spawn(move || rustbird_app::sync::watch_imap(&dir, &profile, tx));
        self.idle_rx = Some(rx);
    }

    fn start_startup_load(&mut self, cx: &mut Context<Self>, rx: Option<Receiver<StartupData>>) {
        self.startup_rx = Some(rx.unwrap_or_else(|| {
            spawn_startup_load(
                self.store.clone(),
                self.profile_dir.clone(),
                self.selected_folder.clone(),
            )
        }));
        self.start_poll(cx);
        self.start_idle_watcher();
    }

    /// (Re)start the background-sync timer for the current interval
    /// (Thunderbird's biff: check every account every N minutes).
    /// Each start bumps `sync_timer_gen`; a previous loop exits on its
    /// next tick when it sees a stale generation.
    fn restart_sync_timer(&mut self, cx: &mut Context<Self>) {
        self.sync_timer_gen += 1;
        let gen = self.sync_timer_gen;
        let minutes = self.settings.sync_interval_minutes;
        if minutes == 0 {
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(u64::from(minutes) * 60))
                    .await;
                let alive = this
                    .update(cx, |app, cx| {
                        if app.sync_timer_gen != gen {
                            return false;
                        }
                        // A sync already running covers this tick.
                        if app.pending.is_none() && !app.profile.accounts.is_empty() {
                            app.start_sync(cx, true);
                        }
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    fn set_sync_interval(&mut self, minutes: u32, cx: &mut Context<Self>) {
        self.settings.sync_interval_minutes = minutes;
        self.save_settings();
        self.restart_sync_timer(cx);
    }

    fn start_mcp(&mut self) {
        match rustbird_mcp::serve_http(self.profile_dir.clone(), self.settings.mcp_port) {
            Ok(server) => {
                self.set_status(format!("MCP server on {}", server.url()));
                self.mcp_server = Some(server);
            }
            Err(e) => {
                self.settings.mcp_enabled = false;
                self.save_settings();
                self.set_status(format!("MCP server failed to start: {}", e));
            }
        }
    }

    fn stop_mcp(&mut self) {
        if let Some(mut server) = self.mcp_server.take() {
            server.shutdown();
        }
    }

    fn save_settings(&self) {
        self.settings.save(&self.profile_dir);
    }

    fn set_theme_pref(&mut self, pref: ThemePref, _cx: &mut Context<Self>) {
        self.settings.theme = pref;
        self.save_settings();
        // Re-resolve against the live window appearance on next render.
        self.applied_mode = None;
    }

    fn set_status(&mut self, s: impl Into<String>) {
        self.status = s.into();
    }

    fn refresh_folders(&mut self) {
        let names = self.store.list_folders().unwrap_or_default();
        self.folders = names
            .iter()
            .map(|n| {
                let (total, unread) = self.store.folder_stats(n).unwrap_or((0, 0));
                FolderInfo {
                    name: n.clone(),
                    unread,
                    total,
                }
            })
            .collect();
        if self
            .selected_search
            .as_ref()
            .is_some_and(|id| !self.saved_searches.searches.iter().any(|s| &s.id == id))
        {
            self.selected_search = None;
        }
        if self.selected_search.is_none()
            && !self.folders.iter().any(|f| f.name == self.selected_folder)
        {
            let preferred = self
                .profile
                .accounts
                .first()
                .map(|a| format!("{}/{}", a.folder_prefix(), FOLDER_INBOX));
            if let Some(f) = preferred
                .and_then(|p| self.folders.iter().find(|f| f.name == p).cloned())
                .or_else(|| {
                    self.folders
                        .iter()
                        .find(|f| special_folder(&f.name) == Some(SpecialFolder::Inbox))
                        .cloned()
                })
                .or_else(|| self.folders.first().cloned())
            {
                self.selected_folder = f.name;
            }
        }
    }

    fn active_saved_search(&self) -> Option<&SavedSearch> {
        self.selected_search
            .as_ref()
            .and_then(|id| self.saved_searches.searches.iter().find(|s| &s.id == id))
    }

    /// Folder that owns the selected message (differs from `selected_folder`
    /// inside a cross-folder virtual folder).
    fn selected_message_folder(&self) -> String {
        self.selected_id
            .as_ref()
            .and_then(|id| self.metas.iter().find(|m| &m.id == id))
            .map(|m| m.folder.to_string())
            .unwrap_or_else(|| self.selected_folder.clone())
    }

    fn run_query(&self, q: &SearchQuery, saved: Option<&SavedSearch>) -> Vec<MessageMeta> {
        match saved {
            Some(s) => match &s.folder {
                Some(f) => self.store.search_folder(f, q).unwrap_or_default(),
                None => self.store.search_all(q).unwrap_or_default(),
            },
            None => self
                .store
                .search_folder(&self.selected_folder, q)
                .unwrap_or_default(),
        }
    }

    fn save_current_search(&mut self) {
        if self.search.trim().is_empty() {
            return;
        }
        let name = truncate(self.search.trim(), 32);
        let folder = if self.selected_search.is_none() {
            Some(self.selected_folder.clone())
        } else {
            None
        };
        let saved = self.saved_searches.upsert(SavedSearch {
            id: String::new(),
            name: name.clone(),
            query: self.search.trim().to_string(),
            folder,
        });
        let _ = self.saved_searches.save(&self.profile_dir);
        self.selected_search = Some(saved.id);
        self.selected_id = None;
        self.message = None;
        self.reading_cache = None;
        self.set_status(format!("Saved search “{}”", name));
        self.refresh_messages();
    }

    fn delete_saved_search(&mut self, id: &str) {
        if self.saved_searches.remove(id) {
            let _ = self.saved_searches.save(&self.profile_dir);
            if self.selected_search.as_deref() == Some(id) {
                self.selected_search = None;
                if !self.folders.iter().any(|f| f.name == self.selected_folder) {
                    if let Some(f) = self.folders.first() {
                        self.selected_folder = f.name.clone();
                    }
                }
                self.selected_id = None;
                self.message = None;
                self.reading_cache = None;
                self.refresh_messages();
            }
        }
    }

    fn select_saved_search(&mut self, id: &str) {
        self.selected_search = Some(id.to_string());
        self.selected_id = None;
        self.message = None;
        self.reading_cache = None;
        self.list_scroll
            .scroll_to_item_strict(0, gpui::ScrollStrategy::Top);
        self.refresh_messages();
    }

    fn inbox_unread(&self) -> usize {
        self.folders
            .iter()
            .filter(|f| special_folder(&f.name) == Some(SpecialFolder::Inbox))
            .map(|f| f.unread)
            .sum()
    }

    fn refresh_messages(&mut self) {
        // Store listings/searches are already newest-first; no re-sort.
        let saved = self.active_saved_search().cloned();
        let metas = if let Some(s) = &saved {
            let mut q = SearchQuery::parse(&s.query);
            if !self.search.trim().is_empty() {
                q.terms.extend(SearchQuery::parse(&self.search).terms);
            }
            self.run_query(&q, Some(s))
        } else if self.search.trim().is_empty() {
            self.store
                .list_messages(&self.selected_folder)
                .unwrap_or_default()
        } else {
            let q = SearchQuery::parse(&self.search);
            self.run_query(&q, None)
        };
        self.apply_metas(metas);
    }

    /// Replace the listing; returns true when the selection changed
    /// and the new first message still needs loading.
    fn apply_metas_inner(&mut self, metas: Vec<MessageMeta>) -> bool {
        self.metas = metas;
        let still = self
            .selected_id
            .as_ref()
            .map(|id| self.metas.iter().any(|m| &m.id == id))
            .unwrap_or(false);
        if !still {
            self.selected_id = self.metas.first().map(|m| m.id.clone());
            self.message = None;
            self.reading_cache = None;
            return self.selected_id.is_some();
        }
        false
    }

    fn apply_metas(&mut self, metas: Vec<MessageMeta>) {
        if self.apply_metas_inner(metas) {
            self.load_selected(false);
        }
    }

    /// Startup/search applies: populate the list now, fetch the first
    /// message's body on a background thread (see `message_rx`).
    fn apply_metas_deferred(&mut self, metas: Vec<MessageMeta>, cx: &mut Context<Self>) {
        if self.apply_metas_inner(metas) {
            self.load_selected_async(cx);
        }
    }

    fn load_selected_async(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected_id.clone() else {
            return;
        };
        let folder = self.selected_message_folder();
        let store = self.store.clone();
        let (tx, rx) = channel();
        self.message_rx = Some(rx);
        thread::spawn(move || {
            let res = store.read_message(&folder, &id).map_err(|e| e.to_string());
            let _ = tx.send((folder, id, res));
        });
        self.start_poll(cx);
    }

    fn select_folder(&mut self, name: &str) {
        self.selected_folder = name.to_string();
        self.selected_search = None;
        self.selected_id = None;
        self.message = None;
        self.reading_cache = None;
        self.list_scroll
            .scroll_to_item_strict(0, gpui::ScrollStrategy::Top);
        self.refresh_messages();
    }

    fn load_selected(&mut self, mark_seen: bool) {
        self.message_rx = None;
        let Some(id) = self.selected_id.clone() else {
            self.message = None;
            return;
        };
        let folder = self.selected_message_folder();
        match self.store.read_message(&folder, &id) {
            Ok(mut m) => {
                if mark_seen && m.flags.is_unread() {
                    if self.store.toggle_flags(&folder, &id, Flags::SEEN).is_ok() {
                        m.flags.insert(Flags::SEEN);
                        if let Some(info) = self.folders.iter_mut().find(|f| f.name == folder) {
                            info.unread = info.unread.saturating_sub(1);
                        }
                    }
                    for meta in self.metas.iter_mut() {
                        if meta.id == id {
                            meta.flags.insert(Flags::SEEN);
                        }
                    }
                }
                if self
                    .remote
                    .as_ref()
                    .is_some_and(|r| r.folder != m.folder || r.id != m.id)
                {
                    self.remote = None;
                }
                self.message = Some(m);
                self.reading_cache = None;
                self.show_html_source = self.settings.show_html_default;
            }
            Err(e) => {
                self.set_status(format!("Cannot read message: {}", e));
                self.message = None;
            }
        }
    }

    fn select_message(&mut self, id: &str) {
        self.selected_id = Some(id.to_string());
        self.load_selected(self.settings.mark_read_on_open);
    }

    fn act_selected(&mut self, op: &str) {
        self.act_selected_confirmed(op, false);
    }

    fn act_selected_confirmed(&mut self, op: &str, confirmed: bool) {
        if op == "delete" && !confirmed && self.settings.confirm_delete {
            self.confirm_delete = true;
            return;
        }
        let Some(id) = self.selected_id.clone() else {
            return;
        };
        let folder = self.selected_message_folder();
        let mut training: Option<(u32, u32)> = None;
        let result = match op {
            "delete" => self.store.delete_message(&folder, &id),
            "archive" => {
                let archive = sibling_special_folder(&folder, FOLDER_ARCHIVE);
                if !self.store.folder_exists(&archive) {
                    let _ = self.store.create_folder(&archive);
                }
                self.store.move_message(&folder, &id, &archive)
            }
            "junk" => match self.store.mark_junk(&self.profile_dir, &folder, &id) {
                Ok(counts) => {
                    training = Some(counts);
                    Ok(())
                }
                Err(e) => Err(e),
            },
            "notjunk" => match self.store.mark_not_junk(&self.profile_dir, &folder, &id) {
                Ok(counts) => {
                    training = Some(counts);
                    Ok(())
                }
                Err(e) => Err(e),
            },
            "flag" => self
                .store
                .toggle_flags(&folder, &id, Flags::FLAGGED)
                .map(|_| ()),
            _ => Ok(()),
        };
        match result {
            Ok(()) => {
                let suffix = training
                    .map(|(ham, spam)| format!(" (training: {} ham / {} spam)", ham, spam))
                    .unwrap_or_default();
                self.set_status(format!(
                    "{}: message {}{}",
                    op,
                    &id[..id.len().min(12)],
                    suffix
                ));
                if op == "flag" {
                    if let Some(m) = &mut self.message {
                        m.flags.toggle(Flags::FLAGGED);
                    }
                    for meta in self.metas.iter_mut() {
                        if meta.id == id {
                            meta.flags.toggle(Flags::FLAGGED);
                        }
                    }
                } else {
                    self.selected_id = None;
                    self.message = None;
                    self.refresh_folders();
                    self.refresh_messages();
                }
            }
            Err(e) => self.set_status(format!("{} failed: {}", op, e)),
        }
    }

    fn default_account_id(&self) -> String {
        self.profile
            .accounts
            .first()
            .map(|a| a.id.clone())
            .unwrap_or_default()
    }

    fn compose_new(&mut self) {
        if self.profile.accounts.is_empty() {
            self.show_accounts = true;
            self.set_status("Add an account first (Account Settings)");
            return;
        }
        self.compose = Some(ComposeState::new(self.default_account_id()));
    }

    /// Fetch the open message's remote images in the background, then
    /// rebuild its body with them inlined.
    fn load_remote_images(&mut self, cx: &mut Context<Self>) {
        let (Some(msg), Some(cache)) = (self.message.as_ref(), self.reading_cache.as_ref()) else {
            return;
        };
        if cache.folder != msg.folder || cache.id != msg.id || cache.remote_urls.is_empty() {
            return;
        }
        if self
            .remote
            .as_ref()
            .is_some_and(|r| r.folder == msg.folder && r.id == msg.id && r.loading)
        {
            return;
        }
        let urls: Vec<String> = cache.remote_urls.as_ref().clone();
        let (folder, id) = (msg.folder.clone(), msg.id.clone());
        self.remote = Some(RemoteImagesState {
            folder: folder.clone(),
            id: id.clone(),
            total: urls.len(),
            loading: true,
            images: Default::default(),
            failed: 0,
        });
        let (tx, rx) = channel();
        thread::spawn(move || {
            let _ = tx.send(remote_images::fetch_all(urls));
        });
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let done = this
                .update(cx, |app, cx| {
                    let result = match rx.try_recv() {
                        Ok(r) => Some(r),
                        Err(std::sync::mpsc::TryRecvError::Empty) => return false,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
                    };
                    if let Some(state) = app
                        .remote
                        .as_mut()
                        .filter(|r| r.folder == folder && r.id == id)
                    {
                        state.loading = false;
                        match result {
                            Some(r) => {
                                state.failed = r.failed;
                                state.images = r.images;
                            }
                            None => state.failed = state.total,
                        }
                        if app
                            .reading_cache
                            .as_ref()
                            .is_some_and(|c| c.folder == folder && c.id == id)
                        {
                            app.reading_cache = None;
                        }
                        cx.notify();
                    }
                    true
                })
                .unwrap_or(true);
            if done {
                break;
            }
        })
        .detach();
    }

    /// Privacy notice above an HTML body with blocked remote images, with
    /// the button that loads them; progress / partial-failure note after.
    fn remote_images_banner(
        &self,
        msg: &Message,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let total = self.reading_cache.as_ref()?.remote_urls.len();
        if total == 0 {
            return None;
        }
        let state = self
            .remote
            .as_ref()
            .filter(|r| r.folder == msg.folder && r.id == msg.id);
        let (icon, text, button): (KitIcon, String, Option<bool>) = match state {
            None => (
                KitIcon::ShieldCheck,
                "Remote images are blocked to protect your privacy.".to_string(),
                Some(true),
            ),
            Some(r) if r.loading => (
                KitIcon::Image,
                format!(
                    "Loading {} remote image{}…",
                    r.total,
                    if r.total == 1 { "" } else { "s" }
                ),
                Some(false),
            ),
            Some(r) if r.failed > 0 => (
                KitIcon::ImageOff,
                format!(
                    "{} of {} remote images could not be loaded.",
                    r.failed, r.total
                ),
                None,
            ),
            Some(_) => return None,
        };
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .mb(px(14.0))
            .px(px(12.0))
            .py(px(8.0))
            .rounded_lg()
            .border_1()
            .border_color(p.border)
            .bg(p.soft)
            .child(Icon::new(icon).text_color(p.muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .text_color(p.muted)
                    .child(text),
            );
        if let Some(enabled) = button {
            row = row.child(Self::action_button(
                "load-remote-images",
                KitIcon::Image,
                "Load remote images",
                BtnStyle::Normal,
                enabled,
                cx,
                |app, cx| app.load_remote_images(cx),
            ));
        }
        Some(row.into_any_element())
    }

    /// New message from a clicked `mailto:` link (`addr?subject=..&body=..`).
    fn compose_mailto(&mut self, spec: &str) {
        self.compose_new();
        let Some(c) = self.compose.as_mut() else {
            return;
        };
        let (addr, query) = spec.split_once('?').unwrap_or((spec, ""));
        c.to = percent_decode(addr);
        for pair in query.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            match k.to_ascii_lowercase().as_str() {
                "subject" => c.subject = percent_decode(v),
                "body" => c.body = percent_decode(v),
                "cc" => c.cc = percent_decode(v),
                _ => {}
            }
        }
    }

    fn compose_reply(&mut self, all: bool) {
        let Some(msg) = self.message.as_ref() else {
            return;
        };
        let state = reply_state(self.default_account_id(), msg, all);
        self.compose = Some(state);
    }

    fn compose_forward(&mut self) {
        let Some(msg) = self.message.as_ref() else {
            return;
        };
        let state = forward_state(self.default_account_id(), msg);
        self.compose = Some(state);
    }

    /// Returns true when a pending job (or a background search) finished
    /// this call.
    fn poll_pending(&mut self, cx: &mut Context<Self>) -> bool {
        // IMAP IDLE push: signal -> run a normal sync (pending guard
        // inside start_sync; a signal arriving mid-sync is dropped —
        // the running sync already covers the new mail).
        let mut idle_hit = false;
        if let Some(rx) = &self.idle_rx {
            match rx.try_recv() {
                Ok(()) => idle_hit = true,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.idle_rx = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if idle_hit {
            self.start_sync(cx, true);
            return true;
        }
        // Deferred startup load lands here (folders/calendars always apply;
        // metas only if the user hasn't navigated/searched meanwhile).
        let mut startup_hit = None;
        // Hold the startup data until the first frame has rendered,
        // so its presentation is not delayed/repainted by the apply.
        let startup_held = !self.first_frame_rendered;
        if !startup_held {
            if let Some(rx) = &self.startup_rx {
                if let Ok(v) = rx.try_recv() {
                    startup_hit = Some(v);
                }
            }
        }
        if let Some(data) = startup_hit {
            self.startup_rx = None;
            let folder_ok = self.selected_search.is_none()
                && data.folder == self.selected_folder
                && self.search.trim().is_empty();
            let metas = data.metas;
            self.folders = data.folders;
            self.calendars = data.calendars;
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
            if folder_ok {
                self.apply_metas_deferred(metas, cx);
            } else if self.selected_search.is_some() {
                self.refresh_messages();
            } else if !self.folders.iter().any(|f| f.name == self.selected_folder) {
                if let Some(f) = self.folders.first() {
                    self.selected_folder = f.name.clone();
                }
                self.refresh_messages();
            }
            let mut migrated: Vec<String> = Vec::new();
            if data.migration.messages > 0 {
                migrated.push(format!(
                    "{} message(s) from {} folder(s)",
                    data.migration.messages,
                    data.migration.folders.len()
                ));
            }
            if self.tb_accounts.accounts_added > 0 {
                migrated.push(format!("{} account(s)", self.tb_accounts.accounts_added));
            }
            if self.tb_accounts.signatures_filled > 0 {
                migrated.push(format!(
                    "{} account signature(s)",
                    self.tb_accounts.signatures_filled
                ));
            }
            if data.signatures_added > 0 {
                migrated.push(format!(
                    "{} PDF signature(s)",
                    data.signatures_added
                ));
            }
            if !migrated.is_empty() {
                self.set_status(format!("Migrated from Thunderbird: {}", migrated.join(", ")));
            } else if self.status == "Loading…" {
                self.set_status("Ready");
            }
            if data.signatures_added > 0 {
                self.signatures = signature::load_signatures(&self.profile_dir);
            }
            return true;
        }
        // Background search results land here off the UI thread's back.
        let mut search_hit = None;
        if let Some(rx) = &self.search_rx {
            if let Ok(v) = rx.try_recv() {
                search_hit = Some(v);
            }
        }
        if let Some((gen, metas)) = search_hit {
            self.search_rx = None;
            if gen == self.search_gen {
                self.apply_metas_deferred(metas, cx);
            }
            return true;
        }
        // Background first-message load lands here; stale results
        // (selection moved on meanwhile) are discarded.
        let mut msg_hit = None;
        if let Some(rx) = &self.message_rx {
            match rx.try_recv() {
                Ok(v) => msg_hit = Some(v),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.message_rx = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some((folder, id, res)) = msg_hit {
            self.message_rx = None;
            if folder == self.selected_message_folder()
                && self.selected_id.as_deref() == Some(id.as_str())
            {
                match res {
                    Ok(m) => {
                        if self
                            .remote
                            .as_ref()
                            .is_some_and(|r| r.folder != m.folder || r.id != m.id)
                        {
                            self.remote = None;
                        }
                        self.message = Some(m);
                        self.reading_cache = None;
                        self.show_html_source = self.settings.show_html_default;
                    }
                    Err(e) => {
                        self.set_status(format!("Cannot read message: {}", e));
                        self.message = None;
                    }
                }
            }
            return true;
        }
        let Some(rx) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Ok(res) => {
                self.pending = None;
                let was_sending = self.pending_label.starts_with("Sending");
                self.pending_label.clear();
                if let Some(rest) = res.text.strip_prefix("OK:") {
                    self.set_status(rest.trim().to_string());
                    if was_sending {
                        self.compose = None;
                    }
                    self.profile = Profile::load(&self.profile_dir);
                    self.refresh_folders();
                    self.refresh_messages();
                } else {
                    let err = res
                        .text
                        .strip_prefix("ERR:")
                        .unwrap_or(&res.text)
                        .trim()
                        .to_string();
                    self.set_status(format!("Failed: {}", err));
                    if was_sending {
                        if let Some(c) = &mut self.compose {
                            c.error = err;
                        }
                    }
                }
                // Background sync that found new mail: desktop
                // notification (Thunderbird's biff notification).
                if res.notify && !res.new_mail.is_empty() {
                    let (title, body) = new_mail_notification(&res.new_mail);
                    post_new_mail_notification(&title, &body);
                }
                true
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                self.pending_label.clear();
                true
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => false,
        }
    }

    /// Poll the background-thread channels until the pending jobs
    /// finish. No re-render per tick: notify only on completion.
    /// Ticks every 16 ms while a one-shot job (startup load, search,
    /// sync/send) is outstanding so results land on the next frame,
    /// then relaxes to 200 ms for the long-lived IMAP IDLE watcher.
    fn start_poll(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut wait = Duration::from_millis(16);
            loop {
                cx.background_executor().timer(wait).await;
                let (done, fast) = this
                    .update(cx, |app, cx| {
                        if app.poll_pending(cx) {
                            cx.notify();
                        }
                        let done = app.pending.is_none()
                            && app.search_rx.is_none()
                            && app.startup_rx.is_none()
                            && app.idle_rx.is_none()
                            && app.message_rx.is_none();
                        let fast = app.pending.is_some()
                            || app.search_rx.is_some()
                            || app.startup_rx.is_some()
                            || app.message_rx.is_some();
                        (done, fast)
                    })
                    .unwrap_or((true, false));
                if done {
                    break;
                }
                wait = if fast {
                    Duration::from_millis(16)
                } else {
                    Duration::from_millis(200)
                };
            }
        })
        .detach();
    }

    /// Sync all accounts. `notify` raises a desktop notification for
    /// new mail when the sync finishes — background syncs (startup,
    /// IDLE push, interval timer) set it; the manual button does not.
    fn start_sync(&mut self, cx: &mut Context<Self>, notify: bool) {
        if self.pending.is_some() {
            return;
        }
        load_profile_env(&self.profile_dir);
        if self.profile.accounts.is_empty() {
            self.show_accounts = true;
            self.set_status("No accounts configured — add one in Account Settings");
            return;
        }
        let (tx, rx) = channel::<PendingResult>();
        let dir = self.profile_dir.clone();
        let profile = self.profile.clone();
        let store = self.store.clone();
        thread::spawn(move || {
            let opts = SyncOptions {
                calendar: CalendarSync::OAuthAccounts,
                ..SyncOptions::default()
            };
            let mut parts: Vec<String> = Vec::new();
            let mut new_mail: Vec<(String, usize)> = Vec::new();
            let result = rustbird_app::sync::sync_accounts(
                &store,
                &dir,
                &profile.accounts,
                &opts,
                &mut |ev| {
                    parts.push(ev.to_string());
                    if let SyncEvent::Mail { account, new, .. } = ev {
                        if *new > 0 {
                            new_mail.push((account.clone(), *new));
                        }
                    }
                },
            );
            let text = match result {
                Err(e) if !parts.is_empty() => {
                    format!("{} · ERR: {}", parts.join(" · "), e)
                }
                Err(e) => format!("ERR: {}", e),
                Ok(_) if parts.is_empty() => {
                    "ERR: no servers configured for any account".to_string()
                }
                Ok(_) => parts.join(" · "),
            };
            // Keep the full result/error text in <profile>/last-sync.log so long
            // multi-account errors can be read in full.
            let _ = std::fs::write(dir.join("last-sync.log"), &text);
            let _ = tx.send(PendingResult { text, new_mail, notify });
        });
        self.pending = Some(rx);
        self.pending_label = "Get Messages…".to_string();
        self.set_status("Syncing…");
        self.start_poll(cx);
    }

    fn compose_action(&mut self, action: ComposeAction, cx: &mut Context<Self>) {
        let Some(account_id) = self.compose.as_ref().map(|s| s.account_id.clone()) else {
            return;
        };
        let Some(account) = self
            .profile
            .accounts
            .iter()
            .find(|a| a.id == account_id)
            .cloned()
            .or_else(|| self.profile.accounts.first().cloned())
        else {
            self.show_accounts = true;
            return;
        };
        // Build (resolving attachment bytes) under an immutable borrow;
        // errors are written back after the borrow ends.
        let built = {
            let state = self.compose.as_ref().expect("compose checked above");
            if state.recipients().0.is_empty() {
                Err("Enter at least one recipient in To:".to_string())
            } else {
                state.to_message(&account, &self.store)
            }
        };
        let msg = match built {
            Ok(m) => m,
            Err(e) => {
                if let Some(c) = &mut self.compose {
                    c.error = e;
                }
                return;
            }
        };
        let raw = rustbird_mime::build_message(&msg);
        match action {
            ComposeAction::Draft => match rustbird_app::send::save_draft(
                &self.store,
                &self.profile_dir,
                Some(&account),
                &raw,
            ) {
                Ok(_) => {
                    self.set_status("Draft saved");
                    self.compose = None;
                    self.refresh_folders();
                }
                Err(e) => {
                    if let Some(c) = &mut self.compose {
                        c.error = format!("Save draft failed: {}", e);
                    }
                }
            },
            ComposeAction::Later => match rustbird_app::send::queue_outbox(&self.store, &account, &raw) {
                Ok(_) => {
                    self.set_status("Queued in Outbox (Send Later)");
                    self.compose = None;
                    self.refresh_folders();
                }
                Err(e) => {
                    if let Some(c) = &mut self.compose {
                        c.error = format!("Queue failed: {}", e);
                    }
                }
            },
            ComposeAction::Send => {
                if account.smtp.is_none() {
                    if let Some(c) = &mut self.compose {
                        c.error = "Account has no SMTP server configured. Add one in Account Settings, or Save Draft.".into();
                    }
                    return;
                }
                if self.pending.is_some() {
                    return;
                }
                let store = self.store.clone();
                let profile_dir = self.profile_dir.clone();
                let reply_source = self.compose.as_ref().and_then(|c| c.reply_source.clone());
                let (tx, rx) = channel::<PendingResult>();
                thread::spawn(move || {
                    let text = match rustbird_app::send::send_message(
                        &store,
                        &profile_dir,
                        &account,
                        &msg,
                        &raw,
                    ) {
                        Ok(sent) => {
                            if let Some((folder, id)) = &reply_source {
                                let _ = store.add_flags(folder, id, Flags::ANSWERED);
                            }
                            format!("OK: Sent — {}", sent.server_reply)
                        }
                        Err(e) => format!("ERR: {}", e),
                    };
                    let _ = tx.send(PendingResult {
                        text,
                        new_mail: Vec::new(),
                        notify: false,
                    });
                });
                self.pending = Some(rx);
                self.pending_label = "Sending…".to_string();
                if let Some(c) = &mut self.compose {
                    c.error.clear();
                }
                self.start_poll(cx);
            }
        }
    }

    fn import_mbox(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("mbox", &["mbox", "txt"])
            .pick_file()
        {
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let folder = self
                        .selected_folder
                        .split_once('/')
                        .map(|(prefix, _)| format!("{}/{}", prefix, FOLDER_INBOX))
                        .or_else(|| {
                            self.profile
                                .accounts
                                .first()
                                .map(|a| format!("{}/{}", a.folder_prefix(), FOLDER_INBOX))
                        })
                        .unwrap_or_else(|| FOLDER_INBOX.to_string());
                    match self.store.import_mbox(&folder, &bytes) {
                        Ok(n) => {
                            self.set_status(format!("Imported {} messages into {}", n, folder));
                            self.refresh_folders();
                            self.refresh_messages();
                        }
                        Err(e) => self.set_status(format!("Import failed: {}", e)),
                    }
                }
                Err(e) => self.set_status(format!("Read failed: {}", e)),
            }
        }
    }

    fn export_folder(&mut self) {
        let folder = self.selected_folder.clone();
        if let Some(path) = rfd::FileDialog::new()
            .set_file_name(format!("{}.mbox", folder.to_ascii_lowercase()))
            .save_file()
        {
            match self.store.export_mbox(&folder) {
                Ok(bytes) => match std::fs::write(&path, &bytes) {
                    Ok(()) => self.set_status(format!("Exported {} to {}", folder, path.display())),
                    Err(e) => self.set_status(format!("Export failed: {}", e)),
                },
                Err(e) => self.set_status(format!("Export failed: {}", e)),
            }
        }
    }

    /// Current settings, accounts and password values as plain backup data.
    fn backup_payload(&self) -> serde_json::Value {
        let mut files = serde_json::Map::new();
        for name in BACKUP_FILES {
            if let Ok(text) = std::fs::read_to_string(self.profile_dir.join(name)) {
                files.insert((*name).to_string(), serde_json::Value::String(text));
            }
        }
        let mut passwords = serde_json::Map::new();
        for a in &self.profile.accounts {
            for server in [&a.imap, &a.pop3, &a.smtp].into_iter().flatten() {
                if let Some(k) = &server.password_env {
                    if !passwords.contains_key(k) {
                        if let Ok(v) = std::env::var(k) {
                            if !v.is_empty() {
                                passwords.insert(k.clone(), serde_json::Value::String(v));
                            }
                        }
                    }
                }
                if let Some(label) = &server.password_keychain {
                    let key = format!("keychain:{}", label);
                    if !passwords.contains_key(&key) {
                        if let Some(v) = server.password() {
                            if !v.is_empty() {
                                passwords.insert(key, serde_json::Value::String(v));
                            }
                        }
                    }
                }
            }
        }
        serde_json::json!({ "files": files, "passwords": passwords })
    }

    fn backup_export(&mut self, standalone: bool, cx: &mut Context<Self>) {
        let payload = self.backup_payload();
        let plain = match serde_json::to_string(&payload) {
            Ok(s) => s,
            Err(e) => {
                self.set_status(format!("Backup failed: {}", e));
                cx.notify();
                return;
            }
        };
        let (sealed, key_text) = match backup_seal_opaque(&plain, !standalone) {
            Ok(v) => v,
            Err(e) => {
                self.set_status(format!("Backup failed: {}", e));
                cx.notify();
                return;
            }
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let path = rfd::FileDialog::new()
                .set_file_name(random_filename())
                .save_file();
            let Some(path) = path else {
                let _ = tx.send(None);
                return;
            };
            if let Some(k) = key_text.as_deref() {
                let key_path = rfd::FileDialog::new()
                    .set_file_name(random_filename())
                    .save_file();
                let Some(key_path) = key_path else {
                    let _ = tx.send(None);
                    return;
                };
                let _ = tx.send(Some((path, Some(key_path), Some(k.to_string()))));
            } else {
                let _ = tx.send(Some((path, None, None)));
            }
        });
        cx.spawn(async move |this, cx| {
            let saved = loop {
                match rx.try_recv() {
                    Ok(p) => break p,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(60))
                            .await;
                    }
                    Err(_) => break None,
                }
            };
            let msg = match saved {
                None => "Backup export cancelled".to_string(),
                Some((path, key_path, key_text)) => {
                    let key_note = if let (Some(kp), Some(k)) = (key_path, key_text) {
                        match std::fs::write(&kp, k.as_bytes()) {
                            Ok(()) => format!("; key saved to {}", kp.display()),
                            Err(e) => format!("; key save failed: {}", e),
                        }
                    } else {
                        String::new()
                    };
                    match std::fs::write(&path, &sealed) {
                        Ok(()) => format!("Encrypted backup saved to {}{}", path.display(), key_note),
                        Err(e) => format!("Backup failed: {}", e),
                    }
                }
            };
            let _ = this.update(cx, |app, cx| {
                app.set_status(msg);
                cx.notify();
            });
        })
        .detach();
    }

    fn backup_import(&mut self, cx: &mut Context<Self>) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let path = rfd::FileDialog::new().pick_file();
            let Some(path) = path else {
                let _ = tx.send(None);
                return;
            };
            let bytes = std::fs::read(&path).unwrap_or_default();
            let mut key = None;
            if backup_needs_key(&bytes) {
                let Some(kp) = rfd::FileDialog::new().pick_file() else {
                    let _ = tx.send(None);
                    return;
                };
                if let Ok(k) = std::fs::read_to_string(kp) {
                    key = Some(k.trim().to_string());
                }
                if key.is_none() {
                    let _ = tx.send(None);
                    return;
                }
            }
            let _ = tx.send(Some((path, key)));
        });
        cx.spawn(async move |this, cx| {
            let picked = loop {
                match rx.try_recv() {
                    Ok(p) => break p,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(60))
                            .await;
                    }
                    Err(_) => break None,
                }
            };
            let Some((path, key)) = picked else { return; };
            let _ = this.update(cx, |app, cx| app.backup_import_path(path, key, cx));
        })
        .detach();
    }

    fn backup_import_path(
        &mut self,
        path: std::path::PathBuf,
        key: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                self.set_status(format!("Backup read failed: {}", e));
                cx.notify();
                return;
            }
        };
        let pass = key.or_else(|| {
            if self.backup_passphrase.trim().is_empty() {
                None
            } else {
                Some(self.backup_passphrase.clone())
            }
        });
        let val = match backup_open_bytes(&bytes, pass.as_deref()) {
            Ok(v) => v,
            Err(e) => {
                self.set_status(format!("Import failed: {}", e));
                cx.notify();
                return;
            }
        };
        let Some(files) = val.get("files").and_then(|v| v.as_object()) else {
            self.set_status("Import failed: backup has no files");
            cx.notify();
            return;
        };
        if let Ok(current) = serde_json::to_string(&self.backup_payload()) {
            if let Ok((sealed, _)) = backup_seal_opaque(&current, false) {
                let dir = self.profile_dir.join("backups");
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::fs::write(dir.join(random_filename()), sealed);
            }
        }
        let mut count = 0usize;
        for (name, content) in files {
            if !BACKUP_FILES.contains(&name.as_str()) {
                continue;
            }
            let Some(s) = content.as_str() else {
                continue;
            };
            match std::fs::write(self.profile_dir.join(name), s) {
                Ok(()) => count += 1,
                Err(e) => {
                    self.set_status(format!("Import failed on {}: {}", name, e));
                    cx.notify();
                    return;
                }
            }
        }
        // Restore passwords: process env now, and <profile>/.env so they are
        // loaded again on the next start.
        let mut env_updates: Vec<(String, String)> = Vec::new();
        if let Some(pws) = val.get("passwords").and_then(|v| v.as_object()) {
            for (k, v) in pws {
                let Some(s) = v.as_str() else {
                    continue;
                };
                if let Some(label) = k.strip_prefix("keychain:") {
                    let _ = rustbird_core::keychain_set(label, s);
                    continue;
                }
                let valid_key = !k.is_empty()
                    && k.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_');
                if valid_key && !s.is_empty() {
                    std::env::set_var(k, s);
                    env_updates.push((k.clone(), s.to_string()));
                }
            }
        }
        if !env_updates.is_empty() {
            if let Err(e) = write_profile_env(&self.profile_dir, &env_updates) {
                self.set_status(format!("Passwords restored, but .env write failed: {}", e));
                cx.notify();
                return;
            }
        }
        // Reload everything a backup can change.
        self.profile = Profile::load(&self.profile_dir);
        self.address_book = AddressBook::load(&self.profile_dir);
        self.settings = GuiSettings::load(&self.profile_dir);
        self.new_account_form();
        self.reading_cache = None;
        self.applied_mode = None; // re-apply the imported theme on next render
        self.refresh_folders();
        self.set_status(format!("Imported {} file(s) from encrypted backup", count));
        cx.notify();
    }

    /// Save attachment `idx` of the open message, decoding its bytes
    /// from the store only now (the open message holds metadata only).
    fn save_attachment(&mut self, idx: usize) {
        let (name, folder, id, lazy, held) = {
            let Some(msg) = self.message.as_ref() else {
                return;
            };
            let Some(att) = msg.attachments.get(idx) else {
                return;
            };
            (
                att.filename
                    .clone()
                    .unwrap_or_else(|| "attachment".to_string()),
                msg.folder.clone(),
                msg.id.clone(),
                att.is_lazy(),
                att.data.clone(),
            )
        };
        if let Some(path) = rfd::FileDialog::new().set_file_name(&name).save_file() {
            let result = if lazy {
                match self.store.read_attachment(&folder, &id, idx) {
                    Ok(a) => std::fs::write(&path, &a.data).map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                }
            } else {
                std::fs::write(&path, &held).map_err(|e| e.to_string())
            };
            match result {
                Ok(()) => self.set_status(format!("Saved {}", path.display())),
                Err(e) => self.set_status(format!("Save failed: {}", e)),
            }
        }
    }

    // ------------------------------------------------------ PDF signer
    /// Open the in-app PDF signature editor for a PDF attachment of the
    /// currently displayed message.
    fn open_pdf_editor(&mut self, att_idx: usize, cx: &mut Context<Self>) {
        if let Some(old) = self.pdf_editor.take() {
            let _ = std::fs::remove_dir_all(&old.preview_dir);
        }
        let Some(msg) = self.message.as_ref() else {
            return;
        };
        let Some(att) = msg.attachments.get(att_idx) else {
            return;
        };
        let filename = att
            .filename
            .clone()
            .unwrap_or_else(|| "document.pdf".to_string());
        let folder = msg.folder.clone();
        let message_id = msg.id.clone();
        let lazy = att.is_lazy();
        let held = att.data.clone();
        let bytes = if lazy {
            match self.store.read_attachment(&folder, &message_id, att_idx) {
                Ok(a) => a.data,
                Err(e) => {
                    self.set_status(format!("Cannot read PDF attachment: {e}"));
                    cx.notify();
                    return;
                }
            }
        } else {
            held
        };
        if bytes.is_empty() {
            self.set_status("PDF attachment is empty");
            cx.notify();
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let preview_dir = self.profile_dir.join("pdf-preview").join(format!(
            "{}-{}-{}",
            pdf_safe_name(&message_id),
            att_idx,
            stamp
        ));
        let pages = match pdf::render_pages(&bytes, &preview_dir, 900.0) {
            Ok(p) => p,
            Err(e) => {
                self.set_status(format!("Cannot open PDF: {e}"));
                cx.notify();
                return;
            }
        };
        let mut ed = PdfEditorState {
            folder,
            message_id,
            attachment_idx: att_idx,
            filename,
            pdf_bytes: bytes,
            pages,
            page_idx: 0,
            preview_dir,
            selected_sig: None,
            sig_png: None,
            sig_dims: None,
            placement: [0.35, 0.62, 0.65, 0.74],
            mode: PdfSigMode::Type,
            draw_strokes: Vec::new(),
            drawing: false,
            draw_bounds: Rc::new(Cell::new(Bounds::default())),
            drag: None,
            error: String::new(),
        };
        if let Some(sig) = self.signatures.first() {
            let path = signature::signature_path(&self.profile_dir, sig);
            if let Ok(png) = std::fs::read(&path) {
                if let Some(dims) = signature::png_dimensions(&png) {
                    ed.selected_sig = Some(sig.id.clone());
                    ed.sig_png = Some(png);
                    ed.sig_dims = Some(dims);
                    let geom = ed.pages[0].geometry;
                    ed.placement = pdf_fit_placement(ed.placement, dims, &geom);
                    ed.mode = PdfSigMode::Library;
                }
            }
        }
        self.pdf_editor = Some(ed);
        self.blur_fields();
        cx.notify();
    }

    fn select_pdf_signature(&mut self, id: &str) {
        let Some(sig) = self.signatures.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        let path = signature::signature_path(&self.profile_dir, &sig);
        let png = match std::fs::read(&path) {
            Ok(p) => p,
            Err(e) => {
                if let Some(ed) = self.pdf_editor.as_mut() {
                    ed.error = format!("Cannot read signature: {e}");
                }
                return;
            }
        };
        let Some(dims) = signature::png_dimensions(&png) else {
            if let Some(ed) = self.pdf_editor.as_mut() {
                ed.error = "Signature image is invalid".to_string();
            }
            return;
        };
        if let Some(ed) = self.pdf_editor.as_mut() {
            ed.selected_sig = Some(sig.id);
            ed.sig_png = Some(png);
            ed.sig_dims = Some(dims);
            let geom = ed.pages[ed.page_idx].geometry;
            ed.placement = pdf_fit_placement(ed.placement, dims, &geom);
            ed.error.clear();
        }
    }

    fn pdf_add_signature_png(&mut self, name: &str, png: Vec<u8>) {
        match signature::add_signature(&self.profile_dir, name, &png, None) {
            Ok(sig) => {
                self.signatures = signature::load_signatures(&self.profile_dir);
                self.select_pdf_signature(&sig.id);
                if let Some(ed) = self.pdf_editor.as_mut() {
                    ed.mode = PdfSigMode::Library;
                    ed.error.clear();
                }
                self.set_status(format!("Saved signature \"{}\"", sig.name));
            }
            Err(e) => {
                if let Some(ed) = self.pdf_editor.as_mut() {
                    ed.error = e;
                }
            }
        }
    }

    fn pdf_create_typed(&mut self) {
        let text = self.pdf_sig_text.trim().to_string();
        match signature::render_typed_signature(&text) {
            Ok(png) => self.pdf_add_signature_png(&text, png),
            Err(e) => {
                if let Some(ed) = self.pdf_editor.as_mut() {
                    ed.error = e;
                }
            }
        }
    }

    fn pdf_create_drawn(&mut self) {
        let Some(ed) = self.pdf_editor.as_ref() else {
            return;
        };
        let strokes = ed.draw_strokes.clone();
        match signature::rasterize_strokes(&strokes, PDF_DRAW_W, PDF_DRAW_H) {
            Ok(png) => {
                if let Some(ed) = self.pdf_editor.as_mut() {
                    ed.draw_strokes.clear();
                    ed.drawing = false;
                }
                self.pdf_add_signature_png("Drawn signature", png);
            }
            Err(e) => {
                if let Some(ed) = self.pdf_editor.as_mut() {
                    ed.error = e;
                }
            }
        }
    }

    fn pdf_upload_signature(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Images", &["png", "jpg", "jpeg"])
            .pick_file()
        else {
            return;
        };
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Uploaded signature".to_string());
        match signature::import_signature_image(&path) {
            Ok(png) => self.pdf_add_signature_png(&name, png),
            Err(e) => {
                if let Some(ed) = self.pdf_editor.as_mut() {
                    ed.error = e;
                }
            }
        }
    }

    fn pdf_import_thunderbird_signatures(&mut self) {
        let added = signature::import_thunderbird_signatures(&self.profile_dir);
        self.signatures = signature::load_signatures(&self.profile_dir);
        if added > 0 {
            self.set_status(format!(
                "Imported {} Thunderbird PDF signature(s)",
                added
            ));
        } else {
            self.set_status("No new Thunderbird PDF signatures found");
        }
    }

    fn pdf_delete_signature(&mut self, id: &str) {
        if let Err(e) = signature::delete_signature(&self.profile_dir, id) {
            if let Some(ed) = self.pdf_editor.as_mut() {
                ed.error = e;
            }
            return;
        }
        self.signatures = signature::load_signatures(&self.profile_dir);
        let was_selected = self
            .pdf_editor
            .as_ref()
            .is_some_and(|e| e.selected_sig.as_deref() == Some(id));
        if was_selected {
            if let Some(ed) = self.pdf_editor.as_mut() {
                ed.selected_sig = None;
                ed.sig_png = None;
                ed.sig_dims = None;
            }
            if let Some(first) = self.signatures.first().map(|s| s.id.clone()) {
                self.select_pdf_signature(&first);
            }
        }
    }

    fn pdf_stamp_and_save(&mut self) {
        let Some(ed) = self.pdf_editor.as_ref() else {
            return;
        };
        let Some(png) = ed.sig_png.clone() else {
            if let Some(ed) = self.pdf_editor.as_mut() {
                ed.error = "Choose or create a signature first.".to_string();
            }
            return;
        };
        let stem = ed
            .filename
            .strip_suffix(".pdf")
            .or_else(|| ed.filename.strip_suffix(".PDF"))
            .unwrap_or(&ed.filename)
            .to_string();
        let default_name = format!("{}-signed.pdf", stem);
        let Some(path) = rfd::FileDialog::new()
            .add_filter("PDF", &["pdf"])
            .set_file_name(&default_name)
            .save_file()
        else {
            return;
        };
        let result = pdf::stamp_pdf(&ed.pdf_bytes, ed.page_idx, &png, ed.placement)
            .and_then(|out| std::fs::write(&path, &out).map_err(|e| e.to_string()));
        match result {
            Ok(()) => {
                if let Some(ed) = self.pdf_editor.as_mut() {
                    ed.error.clear();
                }
                self.set_status(format!("Signed PDF saved to {}", path.display()));
            }
            Err(e) => {
                if let Some(ed) = self.pdf_editor.as_mut() {
                    ed.error = format!("Save failed: {e}");
                }
            }
        }
    }

    fn pdf_drag_start(&mut self, kind: PdfDragKind, pos: gpui::Point<gpui::Pixels>) {
        if let Some(ed) = self.pdf_editor.as_mut() {
            ed.drag = Some(PdfDrag {
                kind,
                start_x: pos.x.as_f32(),
                start_y: pos.y.as_f32(),
                start_rect: ed.placement,
            });
        }
    }

    fn pdf_drag_move(&mut self, pos: gpui::Point<gpui::Pixels>) {
        let Some(ed) = self.pdf_editor.as_mut() else {
            return;
        };
        let Some(drag) = ed.drag else {
            return;
        };
        let (pw, ph) = pdf_preview_size(ed);
        if pw <= 0.0 || ph <= 0.0 {
            return;
        }
        let dx = (pos.x.as_f32() - drag.start_x) / pw;
        let dy = (pos.y.as_f32() - drag.start_y) / ph;
        match drag.kind {
            PdfDragKind::Move => {
                let du = drag.start_rect[2] - drag.start_rect[0];
                let dv = drag.start_rect[3] - drag.start_rect[1];
                let u0 = (drag.start_rect[0] + dx).clamp(0.0, (1.0 - du).max(0.0));
                let v0 = (drag.start_rect[1] + dy).clamp(0.0, (1.0 - dv).max(0.0));
                ed.placement = [u0, v0, u0 + du, v0 + dv];
            }
            PdfDragKind::Resize => {
                let du0 = drag.start_rect[2] - drag.start_rect[0];
                let max_du = (1.0 - drag.start_rect[0]).max(0.04);
                let mut new_du = (du0 + dx).clamp(0.04, max_du);
                let geom = ed.pages[ed.page_idx].geometry;
                let (sw, sh) = ed.sig_dims.unwrap_or((1, 1));
                let ratio = (sw.max(1) as f32) / (sh.max(1) as f32);
                let max_dv = (1.0 - drag.start_rect[1]).max(0.02);
                let mut dv = new_du * geom.width / (geom.height * ratio);
                if dv > max_dv {
                    dv = max_dv;
                    new_du = (dv * geom.height * ratio / geom.width).clamp(0.03, max_du);
                }
                ed.placement = [
                    drag.start_rect[0],
                    drag.start_rect[1],
                    drag.start_rect[0] + new_du,
                    drag.start_rect[1] + dv,
                ];
            }
        }
    }

    fn pdf_drag_end(&mut self) {
        if let Some(ed) = self.pdf_editor.as_mut() {
            ed.drag = None;
        }
    }

    fn pdf_draw_start(&mut self, pos: gpui::Point<gpui::Pixels>) {
        let Some(ed) = self.pdf_editor.as_mut() else {
            return;
        };
        let b = ed.draw_bounds.get();
        let x = (pos.x - b.origin.x).as_f32().clamp(0.0, PDF_DRAW_W);
        let y = (pos.y - b.origin.y).as_f32().clamp(0.0, PDF_DRAW_H);
        ed.draw_strokes.push(vec![(x, y)]);
        ed.drawing = true;
        ed.error.clear();
    }

    fn pdf_draw_move(&mut self, pos: gpui::Point<gpui::Pixels>) {
        let Some(ed) = self.pdf_editor.as_mut() else {
            return;
        };
        if !ed.drawing {
            return;
        }
        let b = ed.draw_bounds.get();
        let x = (pos.x - b.origin.x).as_f32().clamp(0.0, PDF_DRAW_W);
        let y = (pos.y - b.origin.y).as_f32().clamp(0.0, PDF_DRAW_H);
        if let Some(last) = ed.draw_strokes.last_mut() {
            if let Some(&(lx, ly)) = last.last() {
                if (lx - x).abs() + (ly - y).abs() < 1.2 {
                    return;
                }
            }
            last.push((x, y));
        }
    }

    fn pdf_draw_end(&mut self) {
        if let Some(ed) = self.pdf_editor.as_mut() {
            ed.drawing = false;
        }
    }

    fn pdf_editor_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let Some(ed) = self.pdf_editor.as_ref() else {
            return div().into_any_element();
        };
        let page = &ed.pages[ed.page_idx];
        let (pw, ph) = pdf_preview_size(ed);
        let page_count = ed.pages.len();

        let top = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child(ed.filename.clone()),
            )
            .child(self.button(
                "pdf-prev-page",
                "Prev",
                BtnStyle::Quiet,
                ed.page_idx > 0,
                cx,
                |app, _cx| {
                    if let Some(ed) = app.pdf_editor.as_mut() {
                        if ed.page_idx > 0 {
                            ed.page_idx -= 1;
                            ed.drag = None;
                        }
                    }
                },
            ))
            .child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child(format!("Page {} of {}", ed.page_idx + 1, page_count)),
            )
            .child(self.button(
                "pdf-next-page",
                "Next",
                BtnStyle::Quiet,
                ed.page_idx + 1 < page_count,
                cx,
                |app, _cx| {
                    if let Some(ed) = app.pdf_editor.as_mut() {
                        if ed.page_idx + 1 < ed.pages.len() {
                            ed.page_idx += 1;
                            ed.drag = None;
                        }
                    }
                },
            ))
            .child(self.button(
                "pdf-stamp-save",
                "Stamp & Save…",
                BtnStyle::Primary,
                ed.sig_png.is_some(),
                cx,
                |app, _cx| app.pdf_stamp_and_save(),
            ));

        let mut page_box = div()
            .id("pdf-page-preview")
            .relative()
            .w(px(pw))
            .h(px(ph))
            .border_1()
            .border_color(p.border)
            .child(
                img(page.path.clone())
                    .w(px(pw))
                    .h(px(ph))
                    .object_fit(ObjectFit::Contain),
            )
            .on_mouse_move(cx.listener(|app, ev: &MouseMoveEvent, _w, cx| {
                if app
                    .pdf_editor
                    .as_ref()
                    .is_some_and(|e| e.drag.is_some())
                {
                    app.pdf_drag_move(ev.position);
                    cx.notify();
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|app, _ev, _w, cx| {
                if app.pdf_editor.as_ref().is_some_and(|e| e.drag.is_some()) {
                    app.pdf_drag_end();
                    cx.notify();
                }
            }));

        if let (Some(sig_id), Some(_)) = (&ed.selected_sig, &ed.sig_png) {
            if let Some(sig) = self.signatures.iter().find(|s| &s.id == sig_id) {
                let sig_path = signature::signature_path(&self.profile_dir, sig);
                let [u0, v0, u1, v1] = ed.placement;
                let x = u0 * pw;
                let y = v0 * ph;
                let w = ((u1 - u0) * pw).max(12.0);
                let h = ((v1 - v0) * ph).max(12.0);
                let sig_box = div()
                    .id("pdf-sig-placement")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(w))
                    .h(px(h))
                    .border_1()
                    .border_color(p.accent)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|app, ev: &MouseDownEvent, _w, cx| {
                            app.pdf_drag_start(PdfDragKind::Move, ev.position);
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
                    .child(
                        img(sig_path)
                            .w_full()
                            .h_full()
                            .object_fit(ObjectFit::Contain),
                    )
                    .child(
                        div()
                            .id("pdf-sig-resize")
                            .absolute()
                            .right(px(0.0))
                            .bottom(px(0.0))
                            .w(px(14.0))
                            .h(px(14.0))
                            .bg(p.accent)
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|app, ev: &MouseDownEvent, _w, cx| {
                                    app.pdf_drag_start(PdfDragKind::Resize, ev.position);
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            ),
                    );
                page_box = page_box.child(sig_box);
            }
        }

        let mut preview_col = div()
            .flex()
            .flex_col()
            .gap_2()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(top)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .items_center()
                    .justify_center()
                    .child(page_box),
            );
        if ed.sig_png.is_none() {
            preview_col = preview_col.child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child("Choose or create a signature on the right, then drag it onto the page (drag the corner square to resize)."),
            );
        }
        if !ed.error.is_empty() {
            preview_col = preview_col.child(
                div()
                    .text_xs()
                    .text_color(p.danger)
                    .child(ed.error.clone()),
            );
        }

        // Right sidebar: saved signatures + create controls.
        let mut sig_list = div().flex().flex_col().gap_1();
        if self.signatures.is_empty() {
            sig_list = sig_list.child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child("No saved signatures yet. Create one below."),
            );
        }
        for sig in &self.signatures {
            let selected = ed.selected_sig.as_deref() == Some(sig.id.as_str());
            let path = signature::signature_path(&self.profile_dir, sig);
            let click_id = sig.id.clone();
            let del_id = sig.id.clone();
            let row = div()
                .id(SharedString::from(format!("pdf-sig-{}", sig.id)))
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .rounded_md()
                .border_1()
                .border_color(if selected { p.accent } else { p.border })
                .bg(if selected {
                    p.accent.opacity(0.08)
                } else {
                    p.surface
                })
                .px(px(6.0))
                .py(px(4.0))
                .cursor_pointer()
                .on_click(cx.listener(move |app, _ev, _w, cx| {
                    app.select_pdf_signature(&click_id);
                    cx.notify();
                }))
                .child(
                    div()
                        .w(px(96.0))
                        .h(px(34.0))
                        .flex_none()
                        .rounded_sm()
                        .bg(hsla(0.0, 0.0, 1.0, 1.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            img(path)
                                .w(px(90.0))
                                .h(px(30.0))
                                .object_fit(ObjectFit::Contain),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(p.fg)
                        .child(sig.name.clone()),
                )
                .child(self.icon_button(
                    SharedString::from(format!("pdf-sig-del-{}", sig.id)),
                    KitIcon::Trash,
                    "Delete signature",
                    true,
                    cx,
                    move |app, _cx| app.pdf_delete_signature(&del_id),
                ));
            sig_list = sig_list.child(row);
        }

        let mut modes = div().flex().flex_row().gap_1();
        for (mode, label, id) in [
            (PdfSigMode::Type, "Type", "pdf-mode-type"),
            (PdfSigMode::Draw, "Draw", "pdf-mode-draw"),
            (PdfSigMode::Upload, "Upload", "pdf-mode-upload"),
        ] {
            modes = modes.child(self.chip(id, label, ed.mode == mode, cx, move |app, _cx| {
                if let Some(ed) = app.pdf_editor.as_mut() {
                    ed.mode = mode;
                    ed.error.clear();
                }
            }));
        }

        let mode_body = match ed.mode {
            PdfSigMode::Type => div()
                .flex()
                .flex_col()
                .gap_2()
                .child(self.field_row(
                    "Signature text:",
                    FieldId::PdfSigText,
                    "pdf-sig-text",
                    cx,
                ))
                .child(self.button(
                    "pdf-sig-type-create",
                    "Use typed signature",
                    BtnStyle::Normal,
                    !self.pdf_sig_text.trim().is_empty(),
                    cx,
                    |app, _cx| app.pdf_create_typed(),
                ))
                .into_any_element(),
            PdfSigMode::Draw => {
                let strokes = ed.draw_strokes.clone();
                let bounds_cell = ed.draw_bounds.clone();
                let fg = p.fg;
                let draw_canvas = canvas(
                    move |bounds, _window, _cx| {
                        bounds_cell.set(bounds);
                    },
                    move |bounds, _prepaint, window, _cx| {
                        for s in &strokes {
                            if s.is_empty() {
                                continue;
                            }
                            let mut pb = PathBuilder::stroke(px(2.5));
                            let p0 = point(
                                bounds.origin.x + px(s[0].0),
                                bounds.origin.y + px(s[0].1),
                            );
                            pb.move_to(p0);
                            if s.len() == 1 {
                                pb.line_to(point(
                                    bounds.origin.x + px(s[0].0 + 0.5),
                                    bounds.origin.y + px(s[0].1 + 0.5),
                                ));
                            } else {
                                for &(x, y) in &s[1..] {
                                    pb.line_to(point(
                                        bounds.origin.x + px(x),
                                        bounds.origin.y + px(y),
                                    ));
                                }
                            }
                            if let Ok(path) = pb.build() {
                                window.paint_path(path, fg);
                            }
                        }
                    },
                )
                .size_full();
                let draw_area = div()
                    .id("pdf-draw-canvas")
                    .relative()
                    .w(px(PDF_DRAW_W))
                    .h(px(PDF_DRAW_H))
                    .rounded_md()
                    .border_1()
                    .border_color(p.border)
                    .bg(hsla(0.0, 0.0, 1.0, 1.0))
                    .overflow_hidden()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|app, ev: &MouseDownEvent, _w, cx| {
                            app.pdf_draw_start(ev.position);
                            cx.notify();
                        }),
                    )
                    .on_mouse_move(cx.listener(|app, ev: &MouseMoveEvent, _w, cx| {
                        if app.pdf_editor.as_ref().is_some_and(|e| e.drawing) {
                            app.pdf_draw_move(ev.position);
                            cx.notify();
                        }
                    }))
                    .on_mouse_up(MouseButton::Left, cx.listener(|app, _ev, _w, cx| {
                        if app.pdf_editor.as_ref().is_some_and(|e| e.drawing) {
                            app.pdf_draw_end();
                            cx.notify();
                        }
                    }))
                    .child(draw_canvas);
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(draw_area)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(self.button(
                                "pdf-draw-clear",
                                "Clear",
                                BtnStyle::Quiet,
                                !ed.draw_strokes.is_empty(),
                                cx,
                                |app, _cx| {
                                    if let Some(ed) = app.pdf_editor.as_mut() {
                                        ed.draw_strokes.clear();
                                        ed.drawing = false;
                                    }
                                },
                            ))
                            .child(self.button(
                                "pdf-draw-save",
                                "Save drawn signature",
                                BtnStyle::Normal,
                                !ed.draw_strokes.is_empty(),
                                cx,
                                |app, _cx| app.pdf_create_drawn(),
                            )),
                    )
                    .into_any_element()
            }
            PdfSigMode::Upload => div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child("Upload a PNG or JPEG of your signature on plain paper; the white background is removed automatically."),
                )
                .child(self.button(
                    "pdf-sig-upload",
                    "Choose image…",
                    BtnStyle::Normal,
                    true,
                    cx,
                    |app, _cx| app.pdf_upload_signature(),
                ))
                .into_any_element(),
            PdfSigMode::Library => div()
                .text_xs()
                .text_color(p.muted)
                .child("Select a saved signature above, then drag it on the page.")
                .into_any_element(),
        };

        let sidebar = div()
            .id("pdf-sig-sidebar")
            .flex()
            .flex_col()
            .gap_2()
            .w(px(360.0))
            .flex_none()
            .h(px(548.0))
            .overflow_y_scroll()
            .pr(px(4.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.muted)
                            .child("SAVED SIGNATURES"),
                    )
                    .child(self.button(
                        "pdf-sig-import-tb",
                        "Import Thunderbird",
                        BtnStyle::Quiet,
                        true,
                        cx,
                        |app, _cx| app.pdf_import_thunderbird_signatures(),
                    )),
            )
            .child(sig_list)
            .child(
                div()
                    .pt(px(4.0))
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.muted)
                    .child("CREATE SIGNATURE"),
            )
            .child(modes)
            .child(mode_body);

        let body = div()
            .flex()
            .flex_row()
            .gap_3()
            .p_4()
            .h(px(586.0))
            .child(preview_col)
            .child(sidebar);
        self.overlay_shell("Sign PDF", 1040.0, 640.0, cx, body.into_any_element())
    }

    /// Load an existing account into the Account Settings form for editing.
    fn edit_account(&mut self, id: &str) {
        let Some(a) = self.profile.accounts.iter().find(|a| a.id == id).cloned() else {
            return;
        };
        let hostport = |c: &Option<ServerConfig>| {
            c.as_ref()
                .map(|s| format!("{}:{}", s.host, s.port))
                .unwrap_or_default()
        };
        let user = |c: &Option<ServerConfig>| {
            c.as_ref().map(|s| s.username.clone()).unwrap_or_default()
        };
        let sec = |c: &Option<ServerConfig>, d: Security| {
            c.as_ref().map(|s| s.security).unwrap_or(d)
        };
        let pw_env = [a.imap.as_ref(), a.pop3.as_ref(), a.smtp.as_ref()]
            .into_iter()
            .flatten()
            .find_map(|s| s.password_env.clone())
            .unwrap_or_default();
        let pw_key = [a.imap.as_ref(), a.pop3.as_ref(), a.smtp.as_ref()]
            .into_iter()
            .flatten()
            .find_map(|s| s.password_keychain.clone())
            .unwrap_or_default();
        let oauth = [a.imap.as_ref(), a.pop3.as_ref(), a.smtp.as_ref()]
            .into_iter()
            .flatten()
            .find_map(|s| s.oauth.clone());
        self.account_form = AccountForm {
            email: a.email.clone(),
            name: a.name.clone(),
            imap_host: hostport(&a.imap),
            imap_user: user(&a.imap),
            imap_sec: sec(&a.imap, Security::Tls),
            pop3_host: hostport(&a.pop3),
            pop3_user: user(&a.pop3),
            pop3_sec: sec(&a.pop3, Security::Tls),
            smtp_host: hostport(&a.smtp),
            smtp_user: user(&a.smtp),
            smtp_sec: sec(&a.smtp, Security::Tls),
            password_env: pw_env,
            password_keychain: pw_key,
            password: String::new(),
            oauth_client_id: oauth.as_ref().map(|o| o.client_id.clone()).unwrap_or_default(),
            oauth_secret_env: oauth
                .as_ref()
                .map(|o| o.client_secret_env.clone())
                .unwrap_or_default(),
            exclude_folders: a.sync_exclude_folders.join(", "),
            signature: a
                .signature
                .clone()
                .unwrap_or_default()
                .replace('\n', "\\n"),
            error: String::new(),
        };
        self.account_edit_id = Some(a.id.clone());
    }

    /// Empty the Account Settings form so the next save adds a new account.
    fn new_account_form(&mut self) {
        self.account_form = AccountForm::default();
        self.account_edit_id = None;
    }

    /// Move an account up (-1) or down (+1) in the account list and persist
    /// the new order to accounts.json.
    fn move_account(&mut self, id: &str, delta: i32) {
        let Some(pos) = self.profile.accounts.iter().position(|a| a.id == id) else {
            return;
        };
        let target = pos as i32 + delta;
        if target < 0 || target as usize >= self.profile.accounts.len() {
            return;
        }
        self.profile.accounts.swap(pos, target as usize);
        match self.profile.save(&self.profile_dir) {
            Ok(()) => self.set_status("Account order saved"),
            Err(e) => self.set_status(format!("Could not save account order: {}", e)),
        }
    }

    fn add_account_from_form(&mut self) {
        let f = &self.account_form;
        let email = f.email.trim().to_string();
        if !email.contains('@') {
            self.account_form.error = "Enter a valid email address.".into();
            return;
        }
        let mut imap = server_from(
            &f.imap_host,
            &f.imap_user,
            f.imap_sec,
            if f.imap_sec == Security::Tls {
                993
            } else {
                143
            },
            &f.password_env,
        );
        let mut pop3 = server_from(
            &f.pop3_host,
            &f.pop3_user,
            f.pop3_sec,
            if f.pop3_sec == Security::Tls {
                995
            } else {
                110
            },
            &f.password_env,
        );
        let mut smtp = server_from(
            &f.smtp_host,
            &f.smtp_user,
            f.smtp_sec,
            if f.smtp_sec == Security::Tls {
                465
            } else {
                587
            },
            &f.password_env,
        );
        if imap.is_none() && pop3.is_none() && smtp.is_none() {
            self.account_form.error = "Enter at least one server (IMAP, POP3, or SMTP).".into();
            return;
        }
        if !f.oauth_client_id.trim().is_empty() {
            let provider = form_oauth_provider(f);
            if f.oauth_secret_env.trim().is_empty() && provider == OAuthProvider::Google {
                self.account_form.error = "OAuth client ID needs the secret env var name.".into();
                return;
            }
            let oauth = OAuthConfig {
                provider,
                client_id: f.oauth_client_id.trim().to_string(),
                client_secret_env: f.oauth_secret_env.trim().to_string(),
            };
            for c in [&mut imap, &mut pop3, &mut smtp].into_iter().flatten() {
                c.oauth = Some(oauth.clone());
            }
        }
        let exclude_folders: Vec<String> = f
            .exclude_folders
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !f.password_keychain.trim().is_empty() {
            let label = f.password_keychain.trim().to_string();
            if f.password.is_empty() {
                self.account_form.error = "Enter the password to store in the Keychain.".into();
                return;
            }
            match keychain_set(&label, &f.password) {
                Ok(()) => {
                    for c in [&mut imap, &mut pop3, &mut smtp].into_iter().flatten() {
                        c.password_keychain = Some(label.clone());
                    }
                }
                Err(e) => {
                    self.account_form.error = format!("Keychain store failed: {}", e);
                    return;
                }
            }
        }
        let id = match &self.account_edit_id {
            Some(existing) => existing.clone(),
            None => email.split('@').next().unwrap_or("account").to_string(),
        };
        let acc = Account {
            id: id.clone(),
            name: if f.name.trim().is_empty() {
                email.clone()
            } else {
                f.name.trim().to_string()
            },
            email,
            imap,
            pop3,
            smtp,
            signature: sig_from_form(&f.signature),
            sync_exclude_folders: exclude_folders,
            folder_prefix: None,
        };
        let id = self.profile.upsert_account(acc);
        match self.profile.save(&self.profile_dir) {
            Ok(()) => {
                self.account_form.error.clear();
                self.account_edit_id = Some(id.clone());
                self.set_status(format!("Account {} saved", id));
            }
            Err(e) => self.account_form.error = format!("Save failed: {}", e),
        }
    }

    fn start_oauth_signin(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let f = self.account_form.clone();
        let provider = form_oauth_provider(&f);
        let oauth = match rustbird_app::accounts::resolve_oauth_config(
            &self.profile_dir,
            provider,
            Some(f.oauth_client_id.clone()),
            Some(f.oauth_secret_env.clone()),
        ) {
            Ok(o) => o,
            Err(e) => {
                self.account_form.error = e.to_string();
                return;
            }
        };
        let client_id = oauth.client_id.clone();
        let hint = f.email.trim().to_string();
        let email = hint.clone();
        let user_or_email = |u: &str| {
            if u.trim().is_empty() {
                email.clone()
            } else {
                u.trim().to_string()
            }
        };
        let mk = |host: &str, u: &str, sec: Security, def: u16| -> Option<ServerConfig> {
            server_from(host, u, sec, def, "").map(|mut c| {
                c.oauth = Some(oauth.clone());
                c
            })
        };
        let mut cfgs: Vec<ServerConfig> = Vec::new();
        if let Some(c) = mk(&f.imap_host, &user_or_email(&f.imap_user), f.imap_sec, 993) {
            cfgs.push(c);
        }
        if let Some(c) = mk(&f.pop3_host, &user_or_email(&f.pop3_user), f.pop3_sec, 995) {
            cfgs.push(c);
        }
        if let Some(c) = mk(&f.smtp_host, &user_or_email(&f.smtp_user), f.smtp_sec, 465) {
            cfgs.push(c);
        }
        if cfgs.is_empty() {
            self.account_form.error =
                "Enter at least one server host above before signing in.".into();
            return;
        }
        let secret = match rustbird_proto::oauth::resolve_client_secret(&cfgs[0], &self.profile_dir)
        {
            Ok(s) => s,
            Err(e) => {
                self.account_form.error = e.to_string();
                return;
            }
        };
        let profile_dir = self.profile_dir.clone();
        let edit_id = self.account_edit_id.clone();
        let oauth_for_save = oauth.clone();
        let (tx, rx) = channel::<PendingResult>();
        thread::spawn(move || {
            let name = provider.label();
            let result = rustbird_proto::oauth::run_loopback_oauth(
                provider,
                &client_id,
                secret.as_deref(),
                Some(&hint),
                |_url| {},
            );
            let text = match result {
                Ok(outcome) => {
                    match rustbird_app::accounts::store_tokens(&profile_dir, &cfgs, &outcome) {
                        Ok(done) => {
                            let mut profile = Profile::load(&profile_dir);
                            let mut updated = false;
                            for a in &mut profile.accounts {
                                let matches_id = edit_id.as_deref() == Some(a.id.as_str());
                                let matches_email =
                                    !email.is_empty() && a.email.eq_ignore_ascii_case(&email);
                                if matches_id || matches_email {
                                    for c in [&mut a.imap, &mut a.pop3, &mut a.smtp]
                                        .into_iter()
                                        .flatten()
                                    {
                                        c.oauth = Some(oauth_for_save.clone());
                                    }
                                    updated = true;
                                }
                            }
                            if updated {
                                let _ = profile.save(&profile_dir);
                            }
                            format!("OK: {} sign-in complete ({})", name, done.join(", "))
                        }
                        Err(e) => format!(
                            "ERR: {} sign-in succeeded but saving tokens failed: {}",
                            name, e
                        ),
                    }
                }
                Err(e) => format!("ERR: {} sign-in failed: {}", name, e),
            };
            let _ = tx.send(PendingResult {
                text,
                new_mail: Vec::new(),
                notify: false,
            });
        });
        self.pending = Some(rx);
        self.pending_label = format!("{} sign-in.", provider.label());
        self.set_status("Waiting for browser sign-in (complete it in your browser).");
        self.start_poll(cx);
    }

    /// One-click account: browser sign-in, then auto-create the account
    /// (email from the ID token, provider hosts; Gmail excludes
    /// [Gmail]/All Mail). Uses the client-ID field, else the provider
    /// default (GOOGLE_/MICROSOFT_OAUTH_CLIENT_ID env/.env).
    fn start_oauth_oneclick(&mut self, provider: OAuthProvider, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let f = self.account_form.clone();
        let use_fields = form_oauth_provider(&f) == provider;
        let field = |v: &str| use_fields.then(|| v.to_string());
        let setup = rustbird_app::accounts::OAuthSetup {
            provider,
            client_id: field(&f.oauth_client_id),
            client_secret_env: field(&f.oauth_secret_env),
            email_fallback: Some(f.email.clone()),
            name: Some(f.name.clone()),
            include_all_mail: false,
        };
        let kind = match provider {
            OAuthProvider::Google => "Gmail",
            OAuthProvider::Microsoft => "Microsoft",
        };
        let signin = match rustbird_app::accounts::prepare_oauth_account(&self.profile_dir, setup) {
            Ok(s) => s,
            Err(e) => {
                self.account_form.error = e.to_string();
                return;
            }
        };
        let (tx, rx) = channel::<PendingResult>();
        thread::spawn(move || {
            let text = match signin.run(|_url| {}) {
                Ok(acc) => format!(
                    "OK: {} account {} added - press Get Messages to sync",
                    kind, acc.email
                ),
                Err(e) => format!("ERR: {} sign-in failed: {}", kind, e),
            };
            let _ = tx.send(PendingResult {
                text,
                new_mail: Vec::new(),
                notify: false,
            });
        });
        self.pending = Some(rx);
        self.pending_label = format!("{} sign-in.", kind);
        self.set_status("Waiting for browser sign-in (complete it in your browser).");
        self.start_poll(cx);
    }

    // ------------------------------------------------------------- fields
    fn field_text(&self, f: FieldId) -> &str {
        match f {
            FieldId::Search => &self.search,
            FieldId::ComposeTo => self.compose.as_ref().map(|c| c.to.as_str()).unwrap_or(""),
            FieldId::ComposeCc => self.compose.as_ref().map(|c| c.cc.as_str()).unwrap_or(""),
            FieldId::ComposeBcc => self.compose.as_ref().map(|c| c.bcc.as_str()).unwrap_or(""),
            FieldId::ComposeSubject => self
                .compose
                .as_ref()
                .map(|c| c.subject.as_str())
                .unwrap_or(""),
            FieldId::ComposeBody => self.compose.as_ref().map(|c| c.body.as_str()).unwrap_or(""),
            FieldId::AddrSearch => &self.addr_search,
            FieldId::ContactName => &self.contact_name,
            FieldId::ContactEmail => &self.contact_email,
            FieldId::ContactPhone => &self.contact_phone,
            FieldId::AcctName => &self.account_form.name,
            FieldId::AcctEmail => &self.account_form.email,
            FieldId::ImapHost => &self.account_form.imap_host,
            FieldId::ImapUser => &self.account_form.imap_user,
            FieldId::Pop3Host => &self.account_form.pop3_host,
            FieldId::Pop3User => &self.account_form.pop3_user,
            FieldId::SmtpHost => &self.account_form.smtp_host,
            FieldId::SmtpUser => &self.account_form.smtp_user,
            FieldId::PasswordEnv => &self.account_form.password_env,
            FieldId::OauthClientId => &self.account_form.oauth_client_id,
            FieldId::OauthSecretEnv => &self.account_form.oauth_secret_env,
            FieldId::ExcludeFolders => &self.account_form.exclude_folders,
            FieldId::AcctSignature => &self.account_form.signature,
            FieldId::AcctPasswordKeychain => &self.account_form.password_keychain,
            FieldId::AcctPassword => &self.account_form.password,
            FieldId::BackupPassphrase => &self.backup_passphrase,
            FieldId::CalNewName => &self.cal_new_name,
            FieldId::CalTitle => &self.cal_form.title,
            FieldId::CalDate => &self.cal_form.date,
            FieldId::CalStart => &self.cal_form.start_time,
            FieldId::CalEnd => &self.cal_form.end_time,
            FieldId::CalLocation => &self.cal_form.location,
            FieldId::CalDesc => &self.cal_form.description,
            FieldId::CalReminder => &self.cal_form.reminder,
            FieldId::TaskTitle => &self.task_title,
            FieldId::TaskDue => &self.task_due,
            FieldId::PdfSigText => &self.pdf_sig_text,
        }
    }

    fn field_text_mut(&mut self, f: FieldId) -> &mut String {
        match f {
            FieldId::Search => &mut self.search,
            FieldId::ComposeTo => &mut self.compose.as_mut().expect("compose field").to,
            FieldId::ComposeCc => &mut self.compose.as_mut().expect("compose field").cc,
            FieldId::ComposeBcc => &mut self.compose.as_mut().expect("compose field").bcc,
            FieldId::ComposeSubject => &mut self.compose.as_mut().expect("compose field").subject,
            FieldId::ComposeBody => &mut self.compose.as_mut().expect("compose field").body,
            FieldId::AddrSearch => &mut self.addr_search,
            FieldId::ContactName => &mut self.contact_name,
            FieldId::ContactEmail => &mut self.contact_email,
            FieldId::ContactPhone => &mut self.contact_phone,
            FieldId::AcctName => &mut self.account_form.name,
            FieldId::AcctEmail => &mut self.account_form.email,
            FieldId::ImapHost => &mut self.account_form.imap_host,
            FieldId::ImapUser => &mut self.account_form.imap_user,
            FieldId::Pop3Host => &mut self.account_form.pop3_host,
            FieldId::Pop3User => &mut self.account_form.pop3_user,
            FieldId::SmtpHost => &mut self.account_form.smtp_host,
            FieldId::SmtpUser => &mut self.account_form.smtp_user,
            FieldId::PasswordEnv => &mut self.account_form.password_env,
            FieldId::OauthClientId => &mut self.account_form.oauth_client_id,
            FieldId::OauthSecretEnv => &mut self.account_form.oauth_secret_env,
            FieldId::ExcludeFolders => &mut self.account_form.exclude_folders,
            FieldId::AcctSignature => &mut self.account_form.signature,
            FieldId::AcctPasswordKeychain => &mut self.account_form.password_keychain,
            FieldId::AcctPassword => &mut self.account_form.password,
            FieldId::BackupPassphrase => &mut self.backup_passphrase,
            FieldId::CalNewName => &mut self.cal_new_name,
            FieldId::CalTitle => &mut self.cal_form.title,
            FieldId::CalDate => &mut self.cal_form.date,
            FieldId::CalStart => &mut self.cal_form.start_time,
            FieldId::CalEnd => &mut self.cal_form.end_time,
            FieldId::CalLocation => &mut self.cal_form.location,
            FieldId::CalDesc => &mut self.cal_form.description,
            FieldId::CalReminder => &mut self.cal_form.reminder,
            FieldId::TaskTitle => &mut self.task_title,
            FieldId::TaskDue => &mut self.task_due,
            FieldId::PdfSigText => &mut self.pdf_sig_text,
        }
    }

    fn close_top_overlay(&mut self) {
        if let Some(ed) = self.pdf_editor.take() {
            let _ = std::fs::remove_dir_all(&ed.preview_dir);
        } else if self.compose.is_some() {
            self.compose = None;
            self.set_status("Compose discarded");
        } else if self.confirm_delete {
            self.confirm_delete = false;
        } else if self.show_accounts {
            self.show_accounts = false;
            if self.accounts_from_settings {
                self.accounts_from_settings = false;
                self.show_settings = true;
            }
        } else if self.show_addrbook {
            self.show_addrbook = false;
        } else if self.show_settings {
            self.show_settings = false;
        } else if self.show_event_editor {
            self.show_event_editor = false;
        } else if self.show_about {
            self.show_about = false;
        }
        self.blur_fields();
    }

    fn handle_root_key(
        &mut self,
        ev: &KeyDownEvent,
        focused_input: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &ev.keystroke;
        if ks.key == "escape" {
            self.close_top_overlay();
            cx.notify();
            return;
        }
        // Cmd+Q quits. No native menu is installed, so macOS/GPUI delivers
        // it as an ordinary key event; QuitMode only covers closing the
        // last window, so nothing else terminates the app on this key.
        if ks.modifiers.platform && ks.key == "q" {
            cx.quit();
            return;
        }
        if ks.modifiers.platform && ks.key == "," {
            self.show_settings = true;
            self.blur_fields();
            cx.notify();
            return;
        }
        if ks.modifiers.platform && (ks.key == "1" || ks.key == "2") {
            self.switch_view(if ks.key == "1" {
                AppView::Mail
            } else {
                AppView::Calendar
            });
            cx.notify();
            return;
        }
        // A focused kit input handles its own editing keys.
        if focused_input {
            return;
        }
        // Cmd+C copies the reading-pane selection. The kit Root also
        // binds Copy, but a focused kit input can swallow the action
        // first; handling it here (inputs already returned above)
        // makes body copy deterministic.
        if ks.modifiers.platform && ks.key == "c" {
            let text = gpui_base::TextSelection::selected_text(window, cx)
                .trim()
                .to_string();
            if !text.is_empty() {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            }
            return;
        }
        let overlay_open = self.pdf_editor.is_some()
            || self.compose.is_some()
            || self.confirm_delete
            || self.show_accounts
            || self.show_addrbook
            || self.show_settings
            || self.show_event_editor
            || self.show_about;
        let plain = !(ks.modifiers.platform || ks.modifiers.control || ks.modifiers.alt);
        if overlay_open || !plain {
            return;
        }
        match self.view {
            AppView::Mail => {
                if ks.key == "delete" {
                    self.act_selected("delete");
                    cx.notify();
                }
            }
            AppView::Calendar => {
                if self.cal_handle_key(ks.key.as_str()) {
                    cx.notify();
                }
            }
        }
    }

    fn switch_view(&mut self, view: AppView) {
        if view == AppView::Calendar && self.view != AppView::Calendar {
            self.reload_calendars();
            self.cal_scroll_pending.set(true);
        }
        self.view = view;
        self.blur_fields();
        if self.settings.view != view {
            self.settings.view = view;
            self.save_settings();
        }
    }

    /// Create the kit input states (needs a Window) and mirror their
    /// edits into the app's Strings.
    fn init_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for field in FieldId::SINGLE_LINE {
            let value = self.field_text(field).to_string();
            let state = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(field.placeholder())
                    .default_value(value)
            });
            if field == FieldId::AcctPassword || field == FieldId::BackupPassphrase {
                state.update(cx, |s, cx| s.set_masked(true, window, cx));
            }
            let sub = cx.subscribe(&state, move |app, state, ev: &InputEvent, cx| {
                match ev {
                    InputEvent::Change => {
                        let text = state.read(cx).value().to_string();
                        app.store_field(field, text, cx);
                    }
                    InputEvent::PressEnter { secondary, .. } => {
                        app.field_enter(field, *secondary, cx)
                    }
                    _ => {}
                }
                cx.notify();
            });
            self.inputs.insert(field, state);
            self._input_subs.push(sub);
        }
        let body = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(FieldId::ComposeBody.placeholder())
                .soft_wrap(true)
        });
        let sub = cx.subscribe(&body, |app, state, ev: &InputEvent, cx| {
            match ev {
                InputEvent::Change => {
                    let text = state.read(cx).value().to_string();
                    app.store_field(FieldId::ComposeBody, text, cx);
                }
                InputEvent::PressEnter {
                    secondary: true, ..
                } => app.field_enter(FieldId::ComposeBody, true, cx),
                _ => {}
            }
            cx.notify();
        });
        self.body_input = Some(body);
        self._input_subs.push(sub);
    }

    fn store_field(&mut self, field: FieldId, text: String, cx: &mut Context<Self>) {
        if field.is_compose() && self.compose.is_none() {
            return;
        }
        if *self.field_text(field) == text {
            return;
        }
        *self.field_text_mut(field) = text;
        self.after_field_edit(field, cx);
    }

    fn field_enter(&mut self, field: FieldId, secondary: bool, cx: &mut Context<Self>) {
        if self.compose.is_some() && field.is_compose() {
            // Cmd/Ctrl+Enter sends from compose.
            if secondary {
                self.compose_action(ComposeAction::Send, cx);
            }
        } else if field == FieldId::CalNewName {
            self.cal_create_calendar();
        } else if matches!(field, FieldId::TaskTitle | FieldId::TaskDue) {
            self.cal_add_task();
        } else if self.show_event_editor
            && matches!(
                field,
                FieldId::CalTitle
                    | FieldId::CalDate
                    | FieldId::CalStart
                    | FieldId::CalEnd
                    | FieldId::CalLocation
                    | FieldId::CalDesc
                    | FieldId::CalReminder
            )
        {
            self.cal_submit_form();
        }
    }

    /// Push app-side String changes (prefill, clear, reset) into the kit
    /// inputs, apply pending focus requests, and record which field is
    /// focused. Runs at the top of every render.
    fn sync_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (field, state) in &self.inputs {
            let want = self.field_text(*field);
            if state.read(cx).value().as_ref() != want {
                let want = want.to_string();
                state.update(cx, |s, cx| s.set_value(want, window, cx));
            }
        }
        if let Some(body) = &self.body_input {
            let want = self.field_text(FieldId::ComposeBody);
            if body.read(cx).value().as_ref() != want {
                let want = want.to_string();
                body.update(cx, |s, cx| s.set_value(want, window, cx));
            }
        }
        if self.blur_request {
            self.blur_request = false;
            if self.focused_field(window, cx).is_some() {
                window.focus(&self.focus_handle, cx);
            }
        }
        if let Some(field) = self.focus_request.take() {
            if field == FieldId::ComposeBody {
                if let Some(body) = &self.body_input {
                    body.update(cx, |s, cx| s.focus(window, cx));
                }
            } else if let Some(state) = self.inputs.get(&field) {
                state.update(cx, |s, cx| s.focus(window, cx));
            }
        }
        if window.focused(cx).is_none() {
            window.focus(&self.focus_handle, cx);
        }
        self.active_field = self.focused_field(window, cx);
    }

    fn focused_field(&self, window: &Window, cx: &App) -> Option<FieldId> {
        if let Some(body) = &self.body_input {
            if body.read(cx).focus_handle(cx).is_focused(window) {
                return Some(FieldId::ComposeBody);
            }
        }
        self.inputs
            .iter()
            .find(|(_, s)| s.read(cx).focus_handle(cx).is_focused(window))
            .map(|(f, _)| *f)
    }

    /// Drop keyboard focus from whatever input has it.
    fn blur_fields(&mut self) {
        self.active_field = None;
        self.blur_request = true;
    }

    fn after_field_edit(&mut self, field: FieldId, cx: &mut Context<Self>) {
        if field == FieldId::Search {
            // Debounce: wait 200 ms after the last keystroke, then run
            // the folder search on a background thread. Stale results
            // (superseded by newer keystrokes) are discarded by gen.
            self.search_gen += 1;
            let gen = self.search_gen;
            self.search_rx = None;
            self.selected_id = None;
            self.message = None;
            self.reading_cache = None;
            if self.search.trim().is_empty() {
                // Any in-flight search was just dropped; clear its status.
                self.set_status("Ready");
                self.refresh_messages();
                return;
            }
            self.set_status("Searching…");
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let _ = this.update(cx, |app, cx| {
                    if app.search_gen == gen {
                        app.dispatch_search(gen, cx);
                    }
                });
            })
            .detach();
        }
    }

    fn dispatch_search(&mut self, gen: u64, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let folder = self.selected_folder.clone();
        let query = self.search.clone();
        let saved = self.active_saved_search().cloned();
        let (tx, rx) = channel();
        self.search_rx = Some(rx);
        thread::spawn(move || {
            let mut q = match &saved {
                Some(s) => SearchQuery::parse(&s.query),
                None => SearchQuery::default(),
            };
            q.terms.extend(SearchQuery::parse(&query).terms);
            let metas = match &saved {
                Some(s) => match &s.folder {
                    Some(f) => store.search_folder(f, &q).unwrap_or_default(),
                    None => store.search_all(&q).unwrap_or_default(),
                },
                None => store.search_folder(&folder, &q).unwrap_or_default(),
            };
            let _ = tx.send((gen, metas));
        });
        self.start_poll(cx);
    }
}

// --------------------------------------------------------------------- view
#[derive(Clone, Copy, PartialEq)]
enum BtnStyle {
    Primary,
    Normal,
    Danger,
    Quiet,
}

impl RustbirdApp {
    fn button(
        &self,
        id: impl Into<gpui::ElementId>,
        label: &str,
        kind: BtnStyle,
        enabled: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut RustbirdApp, &mut Context<RustbirdApp>) + 'static,
    ) -> gpui::AnyElement {
        let b = Button::new(id).label(label.to_string()).disabled(!enabled);
        let b = match kind {
            BtnStyle::Primary => b.primary(),
            BtnStyle::Normal => b,
            BtnStyle::Danger => b.danger(),
            BtnStyle::Quiet => b.ghost(),
        };
        b.on_click(cx.listener(move |app, _ev, _window, cx| {
            f(app, cx);
            cx.notify();
        }))
        .into_any_element()
    }

    /// Kit button with a leading Lucide icon and a text label.
    fn action_button(
        id: impl Into<gpui::ElementId>,
        icon: KitIcon,
        label: &str,
        kind: BtnStyle,
        enabled: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut RustbirdApp, &mut Context<RustbirdApp>) + 'static,
    ) -> gpui::AnyElement {
        let b = Button::new(id)
            .label(label.to_string())
            .icon(Icon::new(icon))
            .h(px(34.0))
            .px(px(12.0))
            .min_w(px(44.0))
            .disabled(!enabled);
        let b = match kind {
            BtnStyle::Primary => b.primary(),
            BtnStyle::Normal => b,
            BtnStyle::Danger => b.danger(),
            BtnStyle::Quiet => b.ghost(),
        };
        div()
            .flex_none()
            .child(b.on_click(cx.listener(move |app, _ev, _window, cx| {
                f(app, cx);
                cx.notify();
            })))
            .into_any_element()
    }

    /// Ghost icon-only kit button with a tooltip (toolbar actions).
    fn icon_button(
        &self,
        id: impl Into<gpui::ElementId>,
        icon: KitIcon,
        tooltip: &str,
        enabled: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut RustbirdApp, &mut Context<RustbirdApp>) + 'static,
    ) -> gpui::AnyElement {
        div()
            .flex_none()
            .child(
                Button::new(id)
                    .ghost()
                    .icon(Icon::new(icon))
                    .h(px(34.0))
                    .w(px(36.0))
                    .min_w(px(36.0))
                    .px(px(0.0))
                    .tooltip(tooltip.to_string())
                    .disabled(!enabled)
                    .on_click(cx.listener(move |app, _ev, _window, cx| {
                        f(app, cx);
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn chip(
        &self,
        id: impl Into<gpui::ElementId>,
        label: &str,
        active: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut RustbirdApp, &mut Context<RustbirdApp>) + 'static,
    ) -> gpui::AnyElement {
        let b = Button::new(id)
            .label(label.to_string())
            .small()
            .toggled(active);
        let b = if active { b.primary() } else { b };
        b.on_click(cx.listener(move |app, _ev, _window, cx| {
            f(app, cx);
            cx.notify();
        }))
        .into_any_element()
    }

    /// Text field bound to `field`: a GPUI Kit `Input` (or `Textarea` for
    /// the compose body) whose edits are mirrored into the app's String.
    fn text_input(
        &self,
        field: FieldId,
        id: &'static str,
        multiline: bool,
        _cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if multiline {
            if let Some(body) = &self.body_input {
                return div()
                    .id(id)
                    .flex_1()
                    .min_w_0()
                    .child(Textarea::new(body).h(px(280.0)))
                    .into_any_element();
            }
        }
        match self.inputs.get(&field) {
            Some(state) => div()
                .id(id)
                .flex_1()
                .min_w_0()
                .child(Input::new(state))
                .into_any_element(),
            None => div().id(id).into_any_element(),
        }
    }

    fn field_row(
        &self,
        label: &str,
        field: FieldId,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .child(
                div()
                    .w(px(120.0))
                    .text_sm()
                    .text_color(p.muted)
                    .child(label.to_string()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(self.text_input(field, id, false, cx)),
            )
            .into_any_element()
    }

    fn security_picker(
        &self,
        current: Security,
        prefix: &'static str,
        cx: &mut Context<Self>,
        set: impl Fn(&mut RustbirdApp, Security) + 'static + Copy,
    ) -> gpui::AnyElement {
        let mut row = div().flex().flex_row().gap_1();
        for (sec, label) in [
            (Security::Plain, "Plain"),
            (Security::StartTls, "STARTTLS"),
            (Security::Tls, "SSL/TLS"),
        ] {
            let id: &'static str = match (prefix, sec) {
                ("imap", Security::Plain) => "sec-imap-plain",
                ("imap", Security::StartTls) => "sec-imap-starttls",
                ("imap", _) => "sec-imap-tls",
                ("pop3", Security::Plain) => "sec-pop3-plain",
                ("pop3", Security::StartTls) => "sec-pop3-starttls",
                ("pop3", _) => "sec-pop3-tls",
                ("smtp", Security::Plain) => "sec-smtp-plain",
                ("smtp", Security::StartTls) => "sec-smtp-starttls",
                _ => "sec-smtp-tls",
            };
            row =
                row.child(self.chip(id, label, current == sec, cx, move |app, _cx| set(app, sec)));
        }
        row.into_any_element()
    }
    fn avatar(&self, name: &str, size_px: f32) -> gpui::AnyElement {
        Avatar::new()
            .name(name.to_string())
            .with_size(px(size_px))
            .into_any_element()
    }

    /// Left navigation rail: app icon, Mail / Calendar sections, and
    /// contacts / accounts / settings shortcuts.
    /// Kit title bar: the app draws the window chrome (transparent macOS
    /// titlebar), so the traffic lights sit in-line with our own header.
    fn title_bar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let context = match self.view {
            AppView::Mail => self
                .active_saved_search()
                .map(|s| s.name.clone())
                .unwrap_or_else(|| self.selected_folder.clone()),
            AppView::Calendar => "Calendar".to_string(),
        };
        TitleBar::new()
            .child(
                div()
                    .w(px(28.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .child(app_icon("app-icon-title", 20.0, 5.0)),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_sm()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.fg)
                            .child(context),
                    )
            )
            .child(
                div()
                    .w(px(280.0))
                    .flex_none()
                    .child(self.search_input(FieldId::Search, "search-input", cx)),
            )
            .child(div().w(px(8.0)))
            .into_any_element()
    }

    #[allow(dead_code)]
    fn nav_rail(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let unread = self.inbox_unread();
        let item = |id: &'static str,
                    icon: KitIcon,
                    _label: &'static str,
                    active: bool,
                    badge: Option<String>,
                    cx: &mut Context<Self>,
                    f: Box<dyn Fn(&mut RustbirdApp)>| {
            let mut ic = div()
                .relative()
                .w(px(40.0))
                .h(px(32.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_lg()
                .child(Icon::new(icon).size(px(18.0)).text_color(if active {
                    p.accent
                } else {
                    p.muted
                }));
            ic = if active {
                ic.bg(p.accent.opacity(0.14))
            } else {
                ic.group_hover(id, |s| s.bg(p.hover))
            };
            if let Some(b) = badge {
                ic = ic.child(
                    div()
                        .absolute()
                        .top(px(-3.0))
                        .right(px(-2.0))
                        .min_w(px(16.0))
                        .h(px(16.0))
                        .px(px(4.0))
                        .rounded_full()
                        .bg(p.accent)
                        .border_2()
                        .border_color(p.sidebar)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(p.accent_fg)
                        .text_size(px(9.0))
                        .font_weight(FontWeight::BOLD)
                        .child(b),
                );
            }
            div()
                .id(id)
                .group(id)
                .flex()
                .flex_col()
                .items_center()
                .w(px(44.0))
                .py(px(2.0))
                .cursor_pointer()
                .on_click(cx.listener(move |app, _ev, _w, cx| {
                    f(app);
                    cx.notify();
                }))
                .child(ic)
                .into_any_element()
        };
        let badge = (unread > 0).then(|| {
            if unread > 99 {
                "99+".to_string()
            } else {
                unread.to_string()
            }
        });
        let mail = item(
            "nav-mail",
            KitIcon::Mail,
            "Mail",
            self.view == AppView::Mail,
            badge,
            cx,
            Box::new(|app| app.switch_view(AppView::Mail)),
        );
        let cal = item(
            "nav-cal",
            KitIcon::CalendarDays,
            "Calendar",
            self.view == AppView::Calendar,
            None,
            cx,
            Box::new(|app| app.switch_view(AppView::Calendar)),
        );
        let contacts = item(
            "nav-contacts",
            KitIcon::BookUser,
            "Contacts",
            false,
            None,
            cx,
            Box::new(|app| app.show_addrbook = true),
        );
        let accounts = item(
            "nav-accounts",
            KitIcon::Users,
            "Accounts",
            false,
            None,
            cx,
            Box::new(|app| app.show_accounts = true),
        );
        let settings = item(
            "nav-settings",
            KitIcon::Settings,
            "Settings",
            false,
            None,
            cx,
            Box::new(|app| app.show_settings = true),
        );
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .w(px(52.0))
            .flex_none()
            .h_full()
            .py(px(12.0))
            .bg(p.sidebar)
            .border_r_1()
            .border_color(p.border)
            .child(mail)
            .child(cal)
            .child(div().flex_1())
            .child(contacts)
            .child(accounts)
            .child(settings)
            .into_any_element()
    }

    /// Rounded, icon-led search field bound to `field`.
    fn search_input(
        &self,
        field: FieldId,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        match self.inputs.get(&field) {
            Some(state) => div()
                .id(id)
                .child(
                    Input::new(state)
                        .prefix(
                            Icon::new(KitIcon::Search)
                                .size(px(15.0))
                                .text_color(p.muted),
                        )
                        .cleanable(true),
                )
                .into_any_element(),
            None => div().id(id).into_any_element(),
        }
    }

    /// Small icon-only toolbar button for switching views / opening overlays.
    fn nav_button(
        id: &'static str,
        icon: KitIcon,
        active: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut RustbirdApp, &mut Context<RustbirdApp>) + 'static,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .w(px(32.0))
            .h(px(32.0))
            .flex_none()
            .rounded_md()
            .cursor_pointer()
            .when(active, |d| d.bg(p.accent.opacity(0.14)))
            .when(!active, |d| d.hover(|s| s.bg(p.hover)))
            .child(Icon::new(icon).size(px(18.0)).text_color(if active {
                p.accent
            } else {
                p.muted
            }))
            .on_click(cx.listener(move |app, _ev, _w, cx| {
                f(app, cx);
                cx.notify();
            }))
            .into_any_element()
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let busy = self.pending.is_some();
        let has_account = !self.profile.accounts.is_empty();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(12.0))
            .h(px(46.0))
            .flex_none()
            .bg(p.surface)
            .border_b_1()
            .border_color(p.border)
            .child(Self::nav_button(
                "nav-mail",
                KitIcon::Mail,
                self.view == AppView::Mail,
                cx,
                |app, _cx| app.switch_view(AppView::Mail),
            ))
            .child(Self::nav_button(
                "nav-cal",
                KitIcon::CalendarDays,
                self.view == AppView::Calendar,
                cx,
                |app, _cx| app.switch_view(AppView::Calendar),
            ))
            .child(Self::nav_button(
                "nav-contacts",
                KitIcon::BookUser,
                false,
                cx,
                |app, _cx| app.show_addrbook = true,
            ))
            .child(Self::nav_button(
                "nav-accounts",
                KitIcon::Users,
                false,
                cx,
                |app, _cx| {
                    app.accounts_from_settings = false;
                    app.show_accounts = true;
                },
            ))
            .child(Self::nav_button(
                "nav-settings",
                KitIcon::Settings,
                false,
                cx,
                |app, _cx| app.show_settings = true,
            ))
            .child(div().w(px(1.0)).h(px(22.0)).flex_none().bg(p.border).mx(px(2.0)))
            .child(Self::action_button(
                "tb-compose",
                KitIcon::SquarePen,
                "New Message",
                BtnStyle::Primary,
                has_account,
                cx,
                |app, cx| {
                    app.compose_new();
                    if app.compose.is_some() {
                        app.focus_request = Some(FieldId::ComposeTo);
                    }
                    cx.notify();
                },
            ))
            .child(div().flex_1())
            .when(self.view == AppView::Mail, |d| {
                d.child(Self::action_button(
                    "tb-get",
                    KitIcon::RefreshCw,
                    if busy { "Syncing…" } else { "Get Messages" },
                    BtnStyle::Normal,
                    !busy && has_account,
                    cx,
                    |app, cx| app.start_sync(cx, false),
                ))
            })
            .into_any_element()
    }

    fn folder_pane(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        for f in &self.folders {
            let selected =
                self.selected_search.is_none() && f.name == self.selected_folder;
            let name = f.name.clone();
            let depth = f.name.matches('/').count();
            let leaf_label = f.name.rsplit('/').next().unwrap_or(&f.name).to_string();
            let mut row = div()
                .id(SharedString::from(format!("folder-{}", f.name)))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .pl(px(8.0 + depth as f32 * 14.0))
                .pr(px(8.0))
                .h(px(27.0))
                .flex_none()
                .cursor_pointer()
                .on_click(cx.listener(move |app, _ev, _window, cx| {
                    app.blur_fields();
                    app.select_folder(&name.clone());
                    cx.notify();
                }))
                .child(
                    Icon::new(folder_icon(&f.name))
                        .size(px(15.0))
                        .text_color(if selected { p.accent } else { p.muted }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .font_weight(if selected || f.unread > 0 {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if selected { p.accent } else { p.fg })
                        .child(leaf_label),
                );
            row = if selected {
                row.bg(p.accent.opacity(0.14))
            } else {
                row.hover(|s| s.bg(p.hover))
            };
            if f.unread > 0 {
                row = row.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if selected { p.accent } else { p.muted })
                        .child(f.unread.to_string()),
                );
            }
            rows.push(row.into_any_element());
        }
        if self.folders.is_empty() {
            rows.push(
                div()
                    .px(px(10.0))
                    .text_sm()
                    .text_color(p.muted)
                    .child("No folders yet")
                    .into_any_element(),
            );
        }
        if !self.saved_searches.searches.is_empty() {
            rows.push(
                div()
                    .px(px(8.0))
                    .pt(px(10.0))
                    .pb(px(2.0))
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.muted)
                    .child("SAVED SEARCHES")
                    .into_any_element(),
            );
            for s in &self.saved_searches.searches {
                let selected = self.selected_search.as_deref() == Some(s.id.as_str());
                let id = s.id.clone();
                let del_id = s.id.clone();
                let mut row = div()
                    .id(SharedString::from(format!("vsearch-{}", s.id)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .pl(px(8.0))
                    .pr(px(4.0))
                    .h(px(27.0))
                    .flex_none()
                    .cursor_pointer()
                    .on_click(cx.listener(move |app, _ev, _window, cx| {
                        app.blur_fields();
                        app.select_saved_search(&id.clone());
                        cx.notify();
                    }))
                    .child(
                        Icon::new(KitIcon::FolderSearch)
                            .size(px(15.0))
                            .text_color(if selected { p.accent } else { p.muted }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(if selected {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if selected { p.accent } else { p.fg })
                            .child(s.name.clone()),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("vsearch-del-{}", s.id)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(20.0))
                            .h(px(20.0))
                            .flex_none()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|st| st.bg(p.hover))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |app, _ev, _w, cx| {
                                    cx.stop_propagation();
                                    app.delete_saved_search(&del_id.clone());
                                    cx.notify();
                                }),
                            )
                            .child(Icon::new(KitIcon::X).size(px(12.0)).text_color(p.muted)),
                    );
                row = if selected {
                    row.bg(p.accent.opacity(0.14))
                } else {
                    row.hover(|st| st.bg(p.hover))
                };
                rows.push(row.into_any_element());
            }
        }
        let col = div()
            .flex()
            .flex_col()
            .w(px(196.0))
            .flex_none()
            .h_full()
            .bg(p.sidebar)
            .border_r_1()
            .border_color(p.border)
            .child(
                div()
                    .id("folder-scroll")
                    .track_scroll(&self.folder_scroll)
                    .overflow_y_scroll()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .px(px(4.0))
                    .py(px(8.0))
                    .children(rows),
            );
        col.into_any_element()
    }

    fn message_row(&self, idx: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let m = &self.metas[idx];
        let selected = self.selected_id.as_deref() == Some(m.id.as_str());
        let unread = m.is_unread();
        let flagged = m.flags.contains(Flags::FLAGGED);
        let is_sent_like = matches!(
            special_folder(&m.folder),
            Some(SpecialFolder::Sent | SpecialFolder::Drafts | SpecialFolder::Outbox)
        );
        let who = if is_sent_like && !m.to.is_empty() {
            format!("To: {}", m.to)
        } else {
            m.sender_label().to_string()
        };
        // Text column width: 360px pane - 28 row px - 12 fixed (unread dot
        // 6 + gap 6) = 320px. Sender budget also reserves the date label;
        // subject budget reserves the marker icons. 0.92 factor covers
        // char_em model error (see wrap_line use in the reading pane).
        let date_label = date_friendly(m.date.or(m.internal_date));
        let date_px = date_label.chars().map(char_em).sum::<f32>() * 12.0;
        let sender_em = ((320.0 - 8.0 - date_px) / 14.0 * 0.92).max(4.0);
        let who_shown = ellipsize(&who, sender_em);
        let marker_icons = u8::from(m.has_attachments) + u8::from(flagged);
        let markers_px = if marker_icons > 0 {
            8.0 + f32::from(marker_icons) * 17.0
        } else {
            0.0
        };
        let subject_em = ((320.0 - markers_px) / 14.0 * 0.92).max(4.0);
        let subject = ellipsize(
            if m.subject.is_empty() {
                "(no subject)"
            } else {
                &m.subject
            },
            subject_em,
        );
        let id_clone = m.id.clone();
        let mut markers = div().flex().flex_row().items_center().gap_1().flex_none();
        if m.has_attachments {
            markers = markers.child(
                Icon::new(KitIcon::Paperclip)
                    .size(px(13.0))
                    .text_color(p.muted),
            );
        }
        if flagged {
            markers = markers.child(
                Icon::new(KitIcon::Star)
                    .size(px(13.0))
                    .text_color(rgb(0xf59e0b)),
            );
        }
        let mut row = div()
            .id(SharedString::from(format!("msg-{}", m.id)))
            .flex()
            .flex_row()
            .gap(px(6.0))
            .items_start()
            .px(px(12.0))
            .py(px(7.0))
            .cursor_pointer()
            .on_click(cx.listener(move |app, _ev, _window, cx| {
                app.blur_fields();
                app.select_message(&id_clone.clone());
                cx.notify();
            }))
            .child(
                div().w(px(6.0)).flex_none().pt(px(8.0)).child(
                    div()
                        .w(px(6.0))
                        .h(px(6.0))
                        .rounded_full()
                        .when(unread, |d| d.bg(p.accent)),
                ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(if unread {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(p.fg)
                                    .child(who_shown),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(if unread { p.accent } else { p.muted })
                                    .child(date_label),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_sm()
                                    .text_color(if unread { p.fg } else { p.muted })
                                    .font_weight(if unread {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .child(subject),
                            )
                            .child(markers),
                    ),
            );
        row = if selected {
            row.bg(p.accent.opacity(0.12))
        } else {
            row.hover(|s| s.bg(p.hover))
        };
        row.into_any_element()
    }

    fn message_list(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let folder_info = self.folders.iter().find(|f| f.name == self.selected_folder);
        let (total, unread) = folder_info.map(|f| (f.total, f.unread)).unwrap_or((0, 0));
        let active_search = self.active_saved_search();
        let title = active_search
            .map(|s| s.name.clone())
            .unwrap_or_else(|| {
                folder_info
                    .map(|f| f.name.clone())
                    .unwrap_or_else(|| self.selected_folder.clone())
            });
        let mut sub = match active_search {
            Some(s) => format!(
                "{} matching “{}”",
                self.metas.len(),
                truncate(&s.query, 24)
            ),
            None => {
                let mut sub = format!("{} messages", total);
                if unread > 0 {
                    sub = format!("{} · {} unread", sub, unread);
                }
                sub
            }
        };
        if !self.search.is_empty() {
            sub = format!(
                "{} matching “{}”",
                self.metas.len(),
                truncate(&self.search, 24)
            );
        }
        let mut header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(14.0))
            .h(px(38.0))
            .flex_none()
            .border_b_1()
            .border_color(p.border)
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child(title),
            )
            .child(div().text_xs().text_color(p.muted).child(sub));
        if !self.search.trim().is_empty() {
            header = header.child(div().flex_1()).child(self.icon_button(
                "save-search",
                KitIcon::Bookmark,
                "Save search as virtual folder",
                true,
                cx,
                |app, _cx| app.save_current_search(),
            ));
        }
        let filtering = !self.search.is_empty() || active_search.is_some();
        let body: gpui::AnyElement = if self.metas.is_empty() {
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .py(px(64.0))
                .child(
                    div()
                        .w(px(48.0))
                        .h(px(48.0))
                        .rounded_full()
                        .bg(p.soft)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Icon::new(KitIcon::Inbox).text_color(p.muted)),
                )
                .child(
                    div()
                        .text_color(p.fg)
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(if filtering {
                            "No matches"
                        } else {
                            "All caught up"
                        }),
                )
                .child(
                    div()
                        .text_color(p.muted)
                        .text_xs()
                        .child(if filtering {
                            "Try a different search."
                        } else {
                            "Get Messages to sync, or import an mbox."
                        }),
                )
                .into_any_element()
        } else {
            // Virtualized: only visible rows are built (uniform row height).
            let list = gpui::uniform_list(
                "msg-list",
                self.metas.len(),
                cx.processor(|app, range: std::ops::Range<usize>, _window, cx| {
                    range.map(|i| app.message_row(i, cx)).collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.list_scroll)
            // definite height required: uniform_list paints only the
            // visible range of its own bounds, auto height collapses to 0
            .flex_1()
            .min_h_0()
            .w_full();
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(list)
                .into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .w(px(360.0))
            .flex_none()
            .h_full()
            .bg(p.surface)
            .border_r_1()
            .border_color(p.border)
            .child(header)
            .child(div().flex().flex_col().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    /// iTIP invitation bar at the top of the reading pane: Accept /
    /// Tentative / Decline for a REQUEST, attendee responses for a REPLY,
    /// and calendar removal for a CANCEL of a known invitation.
    fn invitation_bar(&self, p: &Palette, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let (inv, partstat) = {
            let c = self.reading_cache.as_ref()?;
            (c.invitation.clone()?, c.invite_partstat.clone())
        };
        let when = invite_when(inv.start, inv.end, inv.all_day);
        let where_ = if inv.location.is_empty() {
            String::new()
        } else {
            format!(" · {}", inv.location)
        };
        let mut col = div()
            .flex()
            .flex_col()
            .gap_2()
            .w_full()
            .min_w_0()
            .rounded_lg()
            .border_1()
            .border_color(p.accent.opacity(0.35))
            .bg(p.accent.opacity(0.06))
            .px(px(14.0))
            .py(px(12.0));
        match inv.method.as_str() {
            "REQUEST" => {
                let who = if inv.organizer.cn.is_empty() {
                    inv.organizer.email.clone()
                } else {
                    inv.organizer.cn.clone()
                };
                col = col.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(Icon::new(KitIcon::CalendarDays).text_color(p.accent))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.fg)
                                .child(format!("{} invites you to “{}”", who, inv.summary)),
                        ),
                );
                col = col
                    .child(div().text_xs().text_color(p.muted).child(format!(
                        "{}{}",
                        when, where_
                    )))
                    .child({
                        let cur = partstat.unwrap_or_else(|| "NEEDS-ACTION".into());
                        let style = |want: &str| {
                            if cur == want {
                                BtnStyle::Primary
                            } else {
                                BtnStyle::Quiet
                            }
                        };
                        div()
                            .flex()
                            .flex_row()
                            .gap_1()
                            .pt(px(2.0))
                            .child(Self::action_button(
                                "inv-accept",
                                KitIcon::CalendarDays,
                                "Accept",
                                style("ACCEPTED"),
                                true,
                                cx,
                                |app, cx| app.respond_invite("ACCEPTED", cx),
                            ))
                            .child(Self::action_button(
                                "inv-tentative",
                                KitIcon::Clock,
                                "Tentative",
                                style("TENTATIVE"),
                                true,
                                cx,
                                |app, cx| app.respond_invite("TENTATIVE", cx),
                            ))
                            .child(Self::action_button(
                                "inv-decline",
                                KitIcon::Trash,
                                "Decline",
                                style("DECLINED"),
                                true,
                                cx,
                                |app, cx| app.respond_invite("DECLINED", cx),
                            ))
                    });
            }
            "CANCEL" => {
                col = col
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(KitIcon::CalendarDays).text_color(p.muted))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.fg)
                                    .child(format!("“{}” was cancelled", inv.summary)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_1()
                            .pt(px(2.0))
                            .child(Self::action_button(
                                "inv-remove",
                                KitIcon::Trash,
                                "Remove from calendar",
                                BtnStyle::Quiet,
                                true,
                                cx,
                                |app, _cx| app.remove_invite_event(),
                            )),
                    );
            }
            "REPLY" => {
                col = col.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(Icon::new(KitIcon::CalendarDays).text_color(p.accent))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.fg)
                                .child(format!("Responses to “{}”", inv.summary)),
                        ),
                );
                for a in &inv.attendees {
                    let who = if a.cn.is_empty() {
                        a.email.clone()
                    } else {
                        a.cn.clone()
                    };
                    col = col.child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .text_xs()
                            .child(div().text_color(p.fg).child(who))
                            .child(div().text_color(p.muted).child(a.partstat.clone())),
                    );
                }
            }
            _ => return None,
        }
        Some(col.into_any_element())
    }

    /// iTIP reply: send METHOD:REPLY with `partstat` to the organizer,
    /// record the response, and (on ACCEPT) add the event to the default
    /// calendar.
    fn respond_invite(&mut self, partstat: &str, cx: &mut Context<Self>) {
        let Some(inv) = self.reading_cache.as_ref().and_then(|c| c.invitation.clone()) else {
            return;
        };
        let Some(msg) = self.message.clone() else {
            return;
        };
        // Prefer the attendee-matched account when it can actually send;
        // otherwise any account with SMTP.
        let account = self
            .profile
            .accounts
            .iter()
            .find(|a| {
                a.smtp.is_some()
                    && inv
                        .attendees
                        .iter()
                        .any(|t| t.email.eq_ignore_ascii_case(&a.email))
            })
            .or_else(|| self.profile.accounts.iter().find(|a| a.smtp.is_some()))
            .or_else(|| {
                self.profile.accounts.iter().find(|a| {
                    inv.attendees
                        .iter()
                        .any(|t| t.email.eq_ignore_ascii_case(&a.email))
                })
            })
            .cloned();
        let Some(account) = account else {
            self.set_status("No account to reply from");
            return;
        };
        let from = account.identity();
        let reply_ics = imip::build_reply(
            &inv,
            &from.email,
            from.name.as_deref(),
            partstat,
            rustbird_mime::now_unix(),
        );
        let mut c = ComposeMessage::default();
        c.from = from.clone();
        c.to = vec![MailAddress {
            name: if inv.organizer.cn.is_empty() {
                None
            } else {
                Some(inv.organizer.cn.clone())
            },
            email: inv.organizer.email.clone(),
        }];
        c.subject = if msg.subject.to_ascii_lowercase().starts_with("re:") {
            msg.subject.clone()
        } else {
            format!("Re: {}", msg.subject)
        };
        c.text_body = format!("{}: {}", partstat, inv.summary);
        c.attachments = vec![Attachment {
            filename: Some("invite.ics".into()),
            content_type: "text/calendar; method=REPLY".into(),
            data: reply_ics.into_bytes(),
            content_id: None,
            decoded_size: None,
            part_index: None,
        }];
        c.in_reply_to = msg.message_id.clone();
        if let Some(mid) = &msg.message_id {
            c.references = vec![mid.clone()];
        }
        let ts = rustbird_mime::now_unix();
        c.date = Some(ts);
        c.message_id = Some(rustbird_mime::make_message_id(
            ts,
            (ts as u64).wrapping_mul(0x9E3779B97F4A7C15),
            &account.email,
        ));
        let raw = rustbird_mime::build_message(&c);

        // Guards first: a recorded partstat or imported event must mean the
        // reply actually went out.
        if inv.organizer.email.is_empty() {
            self.set_status("Invitation has no organizer");
            return;
        }
        if account.smtp.is_none() {
            self.set_status("Account has no SMTP server configured");
            return;
        }
        if self.pending.is_some() {
            return;
        }

        let mut invites = imip::InviteStore::load(&self.profile_dir);
        invites.upsert(imip::InviteRecord {
            uid: inv.uid.clone(),
            method: inv.method.clone(),
            organizer: inv.organizer.email.clone(),
            organizer_cn: inv.organizer.cn.clone(),
            summary: inv.summary.clone(),
            location: inv.location.clone(),
            start: inv.start,
            end: inv.end,
            all_day: inv.all_day,
            partstat: partstat.to_string(),
            sequence: inv.sequence,
            message: format!("{}#{}", msg.folder, msg.id),
            updated: rustbird_mime::now_unix(),
        });
        if partstat == "ACCEPTED" {
            let cal = CalendarStore::new(&self.profile_dir);
            let def = cal.ensure_default();
            let _ = cal.import_into(&def.id, &inv.raw);
        }
        self.reading_cache = None;

        let store = self.store.clone();
        let profile_dir = self.profile_dir.clone();
        let (tx, rx) = channel::<PendingResult>();
        thread::spawn(move || {
            let text = match rustbird_app::send::send_message(
                &store, &profile_dir, &account, &c, &raw,
            ) {
                Ok(sent) => format!("OK: Sent — {}", sent.server_reply),
                Err(e) => format!("ERR: {}", e),
            };
            let _ = tx.send(PendingResult {
                text,
                new_mail: Vec::new(),
                notify: false,
            });
        });
        self.pending = Some(rx);
        // Not "Sending…": `poll_pending` treats a `Sending` prefix as a
        // compose send and would close an open compose window.
        self.pending_label = "Replying…".to_string();
        self.start_poll(cx);
    }

    /// iMIP cancel: drop the event from the calendar and forget the record.
    fn remove_invite_event(&mut self) {
        let Some(inv) = self.reading_cache.as_ref().and_then(|c| c.invitation.clone()) else {
            return;
        };
        let cal = CalendarStore::new(&self.profile_dir);
        let removed = cal.remove_event(&inv.uid);
        let mut invites = imip::InviteStore::load(&self.profile_dir);
        invites.remove(&inv.uid);
        self.reading_cache = None;
        self.set_status(if removed {
            "Removed from calendar"
        } else {
            "Invitation removed"
        });
    }
    fn reading_pane(&mut self, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let Some(msg) = self.message.as_ref() else {
            let mut col = div()
                .flex_1()
                .min_w_0()
                .h_full()
                .bg(p.surface)
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .px(px(32.0))
                .child(
                    div()
                        .w(px(72.0))
                        .h(px(72.0))
                        .rounded_full()
                        .bg(p.accent.opacity(0.1))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Icon::new(KitIcon::MailOpen)
                                .size(px(30.0))
                                .text_color(p.accent),
                        ),
                )
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.fg)
                        .child("No message selected"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(p.muted)
                        .child("Choose a message from the list to read it here."),
                );
            if self.profile.accounts.is_empty() {
                col = col.child(div().pt(px(8.0)).child(Self::action_button(
                    "welcome-add",
                    KitIcon::Plus,
                    "Add an account",
                    BtnStyle::Primary,
                    true,
                    cx,
                    |app, _cx| app.show_accounts = true,
                )));
            }
            return col.into_any_element();
        };

        let flagged = msg.flags.contains(Flags::FLAGGED);
        let from_label = format_addresses(&msg.from);
        let mut recipients = format!("to {}", format_addresses(&msg.to));
        if !msg.cc.is_empty() {
            recipients = format!("{} · cc {}", recipients, format_addresses(&msg.cc));
        }
        let in_junk = special_folder(&msg.folder) == Some(SpecialFolder::Junk);
        let (junk_label, junk_op) = if in_junk {
            ("Mark Not Junk", "notjunk")
        } else {
            ("Mark as Junk", "junk")
        };
        let actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .flex_none()
            .child(
                self.icon_button("rp-reply", KitIcon::Reply, "Reply", true, cx, |app, _cx| {
                    app.compose_reply(false)
                }),
            )
            .child(self.icon_button(
                "rp-reply-all",
                KitIcon::ReplyAll,
                "Reply All",
                true,
                cx,
                |app, _cx| app.compose_reply(true),
            ))
            .child(self.icon_button(
                "rp-forward",
                KitIcon::Forward,
                "Forward",
                true,
                cx,
                |app, _cx| app.compose_forward(),
            ))
            .child(self.icon_button(
                "rp-flag",
                KitIcon::Star,
                if flagged { "Unflag" } else { "Flag" },
                true,
                cx,
                |app, _cx| app.act_selected("flag"),
            ))
            .child(self.icon_button(
                "rp-archive",
                KitIcon::Archive,
                "Archive",
                true,
                cx,
                |app, _cx| app.act_selected("archive"),
            ))
            .child(self.icon_button(
                "rp-junk",
                KitIcon::MailWarning,
                junk_label,
                true,
                cx,
                move |app, _cx| app.act_selected(junk_op),
            ))
            .child(self.icon_button(
                "rp-delete",
                KitIcon::Trash,
                "Delete",
                true,
                cx,
                |app, _cx| app.act_selected("delete"),
            ));

        // Inner reading-pane width in px: viewport minus folder pane
        // (196), message list (360) and body padding (28*2). The subject
        // is wrapped to this width (see wrap_line); the body is laid out
        // by the rich text view itself.
        let pane_inner_px =
            (window.viewport_size().width.as_f32() - 196.0 - 360.0 - 56.0).max(160.0);
        let subject_max_em = (pane_inner_px - 300.0).max(140.0) / 20.0 * 0.85;
        // Build the display body once per message and the wrapped subject
        // once per width (bucketed to 10px so resizes do not rewrap every
        // frame); HTML source is capped at 64 KiB.
        let width_bucket = (pane_inner_px / 10.0) as i32;
        let stale = self
            .reading_cache
            .as_ref()
            .map(|c| c.folder != msg.folder || c.id != msg.id || c.width_bucket != width_bucket)
            .unwrap_or(true);
        if stale {
            let subject_text = if msg.subject.is_empty() {
                "(no subject)".to_string()
            } else {
                msg.subject.clone()
            };
            let (html, html_truncated) = match &msg.html_body {
                Some(h) => {
                    let mut end = h.len().min(HTML_SOURCE_CAP);
                    while end > 0 && !h.is_char_boundary(end) {
                        end -= 1;
                    }
                    (
                        Some(SharedString::from(h[..end].to_string())),
                        end < h.len(),
                    )
                }
                None => (None, false),
            };
            let same_msg = self
                .reading_cache
                .as_ref()
                .filter(|c| c.folder == msg.folder && c.id == msg.id);
            // First text/calendar attachment that parses as an iTIP
            // invitation, plus the local response recorded for it.
            let invitation = msg.attachments.iter().enumerate().find_map(|(idx, att)| {
                let ct = att.content_type.to_ascii_lowercase();
                let named_ics = att
                    .filename
                    .as_deref()
                    .map(|f| f.to_ascii_lowercase().ends_with(".ics"))
                    .unwrap_or(false);
                if !ct.starts_with("text/calendar") && !named_ics {
                    return None;
                }
                let data = if att.is_lazy() {
                    match self.store.read_attachment(&msg.folder, &msg.id, idx) {
                        Ok(a) => a,
                        Err(_) => return None,
                    }
                } else {
                    att.clone()
                };
                imip::parse_invitation(&String::from_utf8_lossy(&data.data)).ok()
            });
            let invite_partstat = invitation.as_ref().and_then(|inv| {
                imip::InviteStore::load(&self.profile_dir)
                    .get(&inv.uid)
                    .map(|r| r.partstat.clone())
            });
            let (body_html, remote_urls) = match same_msg {
                Some(c) => (c.body_html.clone(), c.remote_urls.clone()),
                None => {
                    let remote = self
                        .remote
                        .as_ref()
                        .filter(|r| r.folder == msg.folder && r.id == msg.id && !r.loading)
                        .map(|r| &r.images);
                    let urls = html_view::select_html(
                        msg.html_body.as_deref(),
                        self.settings.body_as_plain_text,
                    )
                    .map(html_view::remote_image_urls)
                    .unwrap_or_default();
                    (
                        SharedString::from(build_body_html(
                            &self.store,
                            msg,
                            remote,
                            self.settings.body_as_plain_text,
                        )),
                        std::sync::Arc::new(urls),
                    )
                }
            };
            self.reading_cache = Some(ReadingCache {
                folder: msg.folder.clone(),
                id: msg.id.clone(),
                width_bucket,
                body_html,
                remote_urls,
                subject: SharedString::from(wrap_line(&subject_text, subject_max_em).join("\n")),
                html,
                html_truncated,
                invitation,
                invite_partstat,
            });
        }
        let subject_cached = self
            .reading_cache
            .as_ref()
            .map(|c| c.subject.clone())
            .unwrap_or_default();
        let mut body_col = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap(px(2.0))
            .px(px(28.0))
            .py(px(20.0))
            .text_sm()
            .text_color(p.fg)
            .line_height(px(22.0));
        if let Some(bar) = self.invitation_bar(&p, cx) {
            body_col = body_col.child(bar);
        }
        let body_html = self
            .reading_cache
            .as_ref()
            .map(|c| c.body_html.clone())
            .unwrap_or_default();
        let mailto = self.pending_mailto.clone();
        let body_view = gpui_base::TextView::html(
            gpui::ElementId::Name(SharedString::from(format!(
                "body-{}-{}",
                msg.folder, msg.id
            ))),
            body_html,
        )
        .selectable(true)
        .style(
            gpui_base::TextViewStyle::from_theme(&gpui_base::Theme::global(cx))
                .with_foreground(p.fg)
                .with_muted_foreground(p.muted)
                .with_border(p.border)
                .with_link(p.accent)
                .with_paragraph_gap(gpui::rems(0.35)),
        )
        .on_link_click(move |url, _ev, window, cx| {
            let url = url.trim();
            if url.len() > 7 && url[..7].eq_ignore_ascii_case("mailto:") {
                if let Ok(mut slot) = mailto.lock() {
                    *slot = Some(url[7..].to_string());
                }
                window.refresh();
            } else if is_openable_url(url) {
                cx.open_url(url);
            }
        });
        if msg
            .html_body
            .as_deref()
            .is_some_and(|h| !h.trim().is_empty())
        {
            let plain = self.settings.body_as_plain_text;
            body_col = body_col.child(div().child(Self::action_button(
                "toggle-body-as",
                KitIcon::MailOpen,
                if plain {
                    "View as HTML"
                } else {
                    "View as plain text"
                },
                BtnStyle::Quiet,
                true,
                cx,
                |app, _cx| {
                    app.settings.body_as_plain_text = !app.settings.body_as_plain_text;
                    app.reading_cache = None;
                    app.save_settings();
                },
            )));
        }
        if let Some(banner) = self.remote_images_banner(msg, &p, cx) {
            body_col = body_col.child(banner);
        }
        body_col = body_col.child(div().w_full().min_w_0().child(body_view));
        if !msg.attachments.is_empty() {
            let mut grid = div().flex().flex_row().flex_wrap().gap_2();
            for (att_idx, att) in msg.attachments.iter().enumerate() {
                let is_pdf = att.content_type.eq_ignore_ascii_case("application/pdf")
                    || att
                        .filename
                        .as_deref()
                        .map(|f| f.to_ascii_lowercase().ends_with(".pdf"))
                        .unwrap_or(false);
                let mut card = div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .w(px(280.0))
                        .rounded_lg()
                        .border_1()
                        .border_color(p.border)
                        .px(px(12.0))
                        .py(px(10.0))
                        .child(
                            div()
                                .w(px(36.0))
                                .h(px(36.0))
                                .flex_none()
                                .rounded_md()
                                .bg(p.accent.opacity(0.12))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(KitIcon::Paperclip).text_color(p.accent)),
                        )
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
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.fg)
                                        .child(
                                            att.filename
                                                .clone()
                                                .unwrap_or_else(|| "(unnamed)".into()),
                                        ),
                                )
                                .child(div().truncate().text_xs().text_color(p.muted).child(
                                    format!("{} · {}", att.content_type, fmt_size(att.size())),
                                )),
                        )
                        .child(self.icon_button(
                            SharedString::from(format!(
                                "att-save-{}",
                                att.filename.as_deref().unwrap_or("x")
                            )),
                            KitIcon::Download,
                            "Save…",
                            true,
                            cx,
                            move |app, _cx| app.save_attachment(att_idx),
                        ));
                if is_pdf {
                    card = card.child(self.button(
                        SharedString::from(format!("att-sign-{att_idx}")),
                        "Sign PDF…",
                        BtnStyle::Quiet,
                        true,
                        cx,
                        move |app, cx| app.open_pdf_editor(att_idx, cx),
                    ));
                }
                grid = grid.child(card);
            }
            body_col = body_col
                .child(
                    div()
                        .pt(px(20.0))
                        .pb(px(6.0))
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.muted)
                        .child(format!(
                            "{} ATTACHMENT{}",
                            msg.attachments.len(),
                            if msg.attachments.len() == 1 { "" } else { "S" }
                        )),
                )
                .child(grid);
        }
        if msg.html_body.is_some() {
            let show = self.show_html_source;
            let mut wrap = div()
                .flex()
                .flex_col()
                .w_full()
                .min_w_0()
                .gap_2()
                .pt(px(16.0));
            wrap = wrap.child(div().flex().flex_row().child(Self::action_button(
                "toggle-html",
                KitIcon::Code,
                if show {
                    "Hide HTML source"
                } else {
                    "Show HTML source"
                },
                BtnStyle::Quiet,
                true,
                cx,
                |app, _cx| app.show_html_source = !app.show_html_source,
            )));
            if show {
                if let Some(cache) = self.reading_cache.as_ref() {
                    if let Some(html) = &cache.html {
                        wrap = wrap.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .rounded_lg()
                                .bg(p.soft)
                                .p_3()
                                .text_xs()
                                .text_color(p.muted)
                                .whitespace_normal()
                                .child(html.clone()),
                        );
                    }
                    if cache.html_truncated {
                        wrap = wrap.child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("(HTML source truncated to the first 64 KB)"),
                        );
                    }
                }
            }
            body_col = body_col.child(wrap);
        }

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(p.surface)
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .px(px(28.0))
                    .pt(px(18.0))
                    .pb(px(18.0))
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .w_full()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .pt(px(4.0))
                                    .text_xl()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.fg)
                                    .child(subject_cached),
                            )
                            .child(actions),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(self.avatar(&from_label, 40.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.fg)
                                            .child(from_label.clone()),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(recipients),
                                    ),
                            )
                            .child(div().flex_none().text_xs().text_color(p.muted).child(
                                msg.date.map(rustbird_mime::format_date).unwrap_or_default(),
                            )),
                    ),
            )
            .child(
                div()
                    .id("reading-scroll")
                    .track_scroll(&self.reading_scroll)
                    .overflow_y_scroll()
                    .overflow_x_hidden()
                    .w_full()
                    .min_w_0()
                    .flex_1()
                    .min_h_0()
                    .child(body_col),
            )
            .into_any_element()
    }

    fn status_bar(&self, p: &Palette) -> gpui::AnyElement {
        let busy = self.pending.is_some();
        let (dot, text) = if busy {
            (
                rgb(0xf59e0b),
                format!("{}  {}", self.pending_label, self.status),
            )
        } else {
            (rgb(0x10b981), self.status.clone())
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(14.0))
            .h(px(26.0))
            .flex_none()
            .bg(p.surface)
            .border_t_1()
            .border_color(p.border)
            .text_xs()
            .text_color(p.muted)
            .child(
                div()
                    .w(px(7.0))
                    .h(px(7.0))
                    .rounded_full()
                    .flex_none()
                    .bg(dot),
            )
            .child(div().flex_1().min_w_0().truncate().child(text))
            .child(
                div()
                    .text_color(p.faint)
                    .child(self.profile_dir.display().to_string()),
            )
            .into_any_element()
    }

    // ------------------------------------------------------------ overlays
    fn overlay_shell(
        &self,
        title: &str,
        width: f32,
        height: f32,
        cx: &mut Context<Self>,
        content: gpui::AnyElement,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        div()
            .id("overlay-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(0.0, 0.0, 0.0, 0.4))
            .on_click(cx.listener(|app, _ev, _w, cx| {
                // Clicking the dimmed backdrop closes light dialogs (not compose).
                if app.compose.is_none() {
                    app.close_top_overlay();
                    cx.notify();
                }
            }))
            .child(
                div()
                    .id("overlay-panel")
                    .flex()
                    .flex_col()
                    .w(px(width))
                    .max_h(px(height))
                    .h(px(height))
                    .rounded(px(14.0))
                    .bg(p.surface)
                    .text_color(p.fg)
                    .border_1()
                    .border_color(p.border)
                    .shadow_2xl()
                    .overflow_hidden()
                    // Swallow clicks so they don't reach the backdrop.
                    .on_click(|_ev, _w, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .pl(px(22.0))
                            .pr(px(12.0))
                            .h(px(54.0))
                            .flex_none()
                            .border_b_1()
                            .border_color(p.border)
                            .child(
                                div()
                                    .flex_1()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(title.to_string()),
                            )
                            .child(
                                Button::new("overlay-close")
                                    .ghost()
                                    .icon(Icon::new(KitIcon::X))
                                    .tooltip("Close (Esc)")
                                    .on_click(cx.listener(|app, _ev, _window, cx| {
                                        app.close_top_overlay();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("overlay-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.overlay_scroll)
                            .child(content),
                    ),
            )
            .into_any_element()
    }

    fn compose_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let Some(state) = self.compose.as_ref() else {
            return div().into_any_element();
        };
        let busy = self.pending_label.starts_with("Sending");

        let mut from_row = div().flex().flex_row().items_center().gap_2();
        if self.profile.accounts.len() <= 1 {
            let label = self
                .profile
                .accounts
                .first()
                .map(|a| format!("{} <{}>", a.name, a.email))
                .unwrap_or_else(|| "(no account)".into());
            from_row = from_row.child(div().text_sm().text_color(p.fg).child(label));
        } else {
            for a in &self.profile.accounts {
                let aid = a.id.clone();
                let label = format!("{} <{}>", a.name, a.email);
                let id = SharedString::from(format!("from-{}", a.id));
                from_row = from_row.child(self.chip(
                    id,
                    &label,
                    state.account_id == a.id,
                    cx,
                    move |app, _cx| {
                        if let Some(c) = &mut app.compose {
                            c.account_id = aid.clone();
                        }
                    },
                ));
            }
        }

        let mut body = div().flex().flex_col().gap_3().p_5();
        body = body
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .w(px(64.0))
                            .flex_none()
                            .text_sm()
                            .text_color(p.muted)
                            .child("From:"),
                    )
                    .child(from_row),
            )
            .child(self.field_row("To:", FieldId::ComposeTo, "compose-to", cx))
            .child(self.field_row("Cc:", FieldId::ComposeCc, "compose-cc", cx));
        if state.show_bcc {
            body = body.child(self.field_row("Bcc:", FieldId::ComposeBcc, "compose-bcc", cx));
        } else {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(div().w(px(120.0)).text_sm().text_color(p.muted).child(""))
                    .child(self.button(
                        "compose-show-bcc",
                        "Bcc",
                        BtnStyle::Quiet,
                        true,
                        cx,
                        |app, _cx| {
                            if let Some(c) = &mut app.compose {
                                c.show_bcc = true;
                            }
                        },
                    )),
            );
        }
        let templates = load_templates(&self.profile_dir);
        if !templates.is_empty() {
            let mut row = div().flex().flex_row().items_center().gap_2().child(
                div()
                    .w(px(64.0))
                    .flex_none()
                    .text_sm()
                    .text_color(p.muted)
                    .child("Template:"),
            );
            for t in &templates {
                let tmpl = t.clone();
                row = row.child(self.button(
                    SharedString::from(format!("compose-template-{}", t.name)),
                    &t.name,
                    BtnStyle::Quiet,
                    true,
                    cx,
                    move |app, _cx| {
                        if let Some(c) = &mut app.compose {
                            c.apply_template(&tmpl);
                        }
                    },
                ));
            }
            body = body.child(row);
        }
        body = body
            .child(self.field_row("Subject:", FieldId::ComposeSubject, "compose-subject", cx))
            .child(div().h(px(1.0)).bg(p.border).my(px(2.0)))
            .child(self.text_input(FieldId::ComposeBody, "compose-body", true, cx));

        if !state.attachments.is_empty() {
            body = body.child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child("Attachments"),
            );
            for (i, att) in state.attachments.iter().enumerate() {
                let idx = i;
                let id = SharedString::from(format!("compose-att-remove-{}", i));
                body = body.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .rounded_md()
                        .border_1()
                        .border_color(p.border)
                        .bg(p.soft)
                        .px(px(12.0))
                        .py(px(6.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .text_color(p.fg)
                                .child(format!(
                                    "{} ({} bytes)",
                                    att.filename().unwrap_or("(unnamed)"),
                                    att.size()
                                )),
                        )
                        .child(self.button(
                            id,
                            "Remove",
                            BtnStyle::Danger,
                            true,
                            cx,
                            move |app, _cx| {
                                if let Some(c) = &mut app.compose {
                                    if idx < c.attachments.len() {
                                        c.attachments.remove(idx);
                                    }
                                }
                            },
                        )),
                );
            }
        }
        body = body.child(self.button(
            "compose-attach",
            "Attach file…",
            BtnStyle::Normal,
            true,
            cx,
            |app, _cx| {
                if let Some(paths) = rfd::FileDialog::new().pick_files() {
                    if let Some(c) = &mut app.compose {
                        for p in paths {
                            c.attachments.push(ComposeAttachment::from_path(p));
                        }
                    }
                }
            },
        ));
        if !state.error.is_empty() {
            body = body.child(
                div()
                    .rounded_md()
                    .bg(p.danger_bg)
                    .px(px(12.0))
                    .py(px(8.0))
                    .text_sm()
                    .text_color(p.danger)
                    .child(state.error.clone()),
            );
        }
        body = body
            .child(div().h(px(1.0)).bg(p.border))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .child(self.button("compose-send", if busy { "Sending…" } else { "Send" }, BtnStyle::Primary, !busy, cx, |app, cx| app.compose_action(ComposeAction::Send, cx)))
                    .child(self.button("compose-draft", "Save Draft", BtnStyle::Normal, true, cx, |app, cx| app.compose_action(ComposeAction::Draft, cx)))
                    .child(self.button("compose-later", "Send Later", BtnStyle::Normal, true, cx, |app, cx| app.compose_action(ComposeAction::Later, cx)))
                    .child(div().flex_1())
                    .child(self.button("compose-discard", "Discard", BtnStyle::Danger, true, cx, |app, _cx| {
                        app.compose = None;
                        app.set_status("Compose discarded");
                    })),
            )
            .child(div().text_xs().text_color(p.muted).child("Ctrl+Enter (or Cmd+Enter) sends. Bcc recipients are not shown to other recipients."));
        self.overlay_shell("New Message", 760.0, 680.0, cx, body.into_any_element())
    }

    fn accounts_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let body = self.accounts_body(cx);
        self.overlay_shell("Account Settings", 820.0, 610.0, cx, body)
    }

    /// Account list + compact account form, shared by the Account Settings
    /// overlay and the full Settings pane.
    fn accounts_body(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let editing = self.account_edit_id.is_some();
        let section = |title: &str| {
            div()
                .pt(px(8.0))
                .pb(px(1.0))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent)
                        .child(title.to_string()),
                )
        };
        let picker_row = |label: &str, picker: gpui::AnyElement| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .child(div().w(px(140.0)).flex_none().text_sm().text_color(p.muted).child(label.to_string()))
                .child(picker)
                .into_any_element()
        };

        // Left pane: account list and the Add account button.
        let mut left = div()
            .flex()
            .flex_col()
            .gap_2()
            .w(px(215.0))
            .flex_none()
            .p_3()
            .border_r_1()
            .border_color(p.border)
            .bg(p.soft)
            .child(
                div()
                    .px(px(6.0))
                    .pb(px(2.0))
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.muted)
                    .child("ACCOUNTS"),
            );
        let mut list = div().flex().flex_col().gap(px(2.0)).flex_1().min_h_0();
        if self.profile.accounts.is_empty() {
            list = list.child(
                div()
                    .px(px(6.0))
                    .py(px(6.0))
                    .text_xs()
                    .text_color(p.muted)
                    .child("No accounts yet."),
            );
        }
        for (acc_idx, a) in self.profile.accounts.iter().enumerate() {
            let selected = self.account_edit_id.as_deref() == Some(a.id.as_str());
            let aid = a.id.clone();
            let aid_up = a.id.clone();
            let aid_down = a.id.clone();
            let can_up = acc_idx > 0;
            let can_down = acc_idx + 1 < self.profile.accounts.len();
            let display = if a.name.is_empty() { a.email.clone() } else { a.name.clone() };
            let row = div()
                .id(SharedString::from(format!("acct-item-{}", a.id)))
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px(px(6.0))
                .py(px(6.0))
                .rounded_md()
                .cursor_pointer()
                .when(selected, |d| d.bg(p.accent.opacity(0.14)))
                .when(!selected, |d| d.hover(|s| s.bg(p.hover)))
                .on_click(cx.listener(move |app, _ev, _w, cx| {
                    app.edit_account(&aid);
                    cx.notify();
                }))
                .child(self.avatar(&display, 26.0))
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
                                .font_weight(if selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(p.fg)
                                .child(display),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(p.muted)
                                .child(a.email.clone()),
                        ),
                )
                .child(self.icon_button(
                    SharedString::from(format!("acct-up-{}", a.id)),
                    KitIcon::ArrowUp,
                    "Move account up",
                    can_up,
                    cx,
                    move |app, _cx| app.move_account(&aid_up, -1),
                ))
                .child(self.icon_button(
                    SharedString::from(format!("acct-down-{}", a.id)),
                    KitIcon::ArrowDown,
                    "Move account down",
                    can_down,
                    cx,
                    move |app, _cx| app.move_account(&aid_down, 1),
                ));
            list = list.child(row);
        }
        left = left.child(list).child(self.button(
            "acct-new",
            "Add account",
            BtnStyle::Normal,
            true,
            cx,
            |app, _cx| app.new_account_form(),
        ));

        // Right pane: compact form for the selected account or a new one.
        // The pane scrolls internally so the account list stays in place.
        let mut right = div()
            .id("acct-form-scroll")
            .track_scroll(&self.account_scroll)
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .gap_2()
            .p_5();
        right = right.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .pb(px(2.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.fg)
                                .child(if editing { "Edit account" } else { "Add account" }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child(if editing {
                                    "Change the identity, servers or sign-in, then save."
                                } else {
                                    "Fill in the fields below to add a new account."
                                }),
                        ),
                )
                .when(editing, |d| {
                    d.child(self.button(
                        "acct-remove",
                        "Remove",
                        BtnStyle::Danger,
                        true,
                        cx,
                        |app, _cx| {
                            if let Some(id) = app.account_edit_id.clone() {
                                app.profile.accounts.retain(|x| x.id != id);
                                let _ = app.profile.save(&app.profile_dir.clone());
                                app.new_account_form();
                                app.set_status("Account removed");
                            }
                        },
                    ))
                }),
        );
        right = right
            .child(section("Identity"))
            .child(self.field_row("Your name:", FieldId::AcctName, "acct-name", cx))
            .child(self.field_row("Email address:", FieldId::AcctEmail, "acct-email", cx))
            .child(self.field_row("Signature:", FieldId::AcctSignature, "acct-signature", cx))
            .child(section("Incoming mail server"))
            .child(self.field_row("IMAP server:", FieldId::ImapHost, "acct-imap-host", cx))
            .child(self.field_row("IMAP user:", FieldId::ImapUser, "acct-imap-user", cx))
            .child(picker_row(
                "IMAP security:",
                self.security_picker(
                    self.account_form.imap_sec,
                    "imap",
                    cx,
                    |app, s| app.account_form.imap_sec = s,
                ),
            ))
            .child(self.field_row("POP3 server (optional):", FieldId::Pop3Host, "acct-pop3-host", cx))
            .child(self.field_row("POP3 user:", FieldId::Pop3User, "acct-pop3-user", cx))
            .child(picker_row(
                "POP3 security:",
                self.security_picker(
                    self.account_form.pop3_sec,
                    "pop3",
                    cx,
                    |app, s| app.account_form.pop3_sec = s,
                ),
            ))
            .child(section("Outgoing mail server"))
            .child(self.field_row("SMTP server:", FieldId::SmtpHost, "acct-smtp-host", cx))
            .child(self.field_row("SMTP user:", FieldId::SmtpUser, "acct-smtp-user", cx))
            .child(picker_row(
                "SMTP security:",
                self.security_picker(
                    self.account_form.smtp_sec,
                    "smtp",
                    cx,
                    |app, s| app.account_form.smtp_sec = s,
                ),
            ))
            .child(section("Sign-in and passwords"))
            .child(self.field_row("Password env var:", FieldId::PasswordEnv, "acct-pw-env", cx))
            .child(self.field_row("OAuth client ID:", FieldId::OauthClientId, "acct-oauth-id", cx))
            .child(self.field_row("OAuth secret env:", FieldId::OauthSecretEnv, "acct-oauth-secret", cx))
            .child(self.field_row(
                "Keychain account:",
                FieldId::AcctPasswordKeychain,
                "acct-pw-keychain",
                cx,
            ))
            .child(self.field_row(
                "Keychain password:",
                FieldId::AcctPassword,
                "acct-password",
                cx,
            ))
            .child(section("Advanced"))
            .child(self.field_row("Exclude folders:", FieldId::ExcludeFolders, "acct-exclude", cx));
        if !self.account_form.error.is_empty() {
            right = right.child(
                div()
                    .rounded_md()
                    .bg(p.danger_bg)
                    .px(px(10.0))
                    .py(px(7.0))
                    .text_xs()
                    .text_color(p.danger)
                    .child(self.account_form.error.clone()),
            );
        }
        right = right
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .pt(px(8.0))
                    .child(self.button(
                        "acct-add",
                        if editing { "Save changes" } else { "Add account" },
                        BtnStyle::Primary,
                        self.pending.is_none(),
                        cx,
                        |app, _cx| app.add_account_from_form(),
                    ))
                    .child(self.button(
                        "acct-oauth",
                        &format!(
                            "Sign in with {}.",
                            form_oauth_provider(&self.account_form).label()
                        ),
                        BtnStyle::Normal,
                        self.pending.is_none(),
                        cx,
                        |app, cx| app.start_oauth_signin(cx),
                    ))
                    .child(self.button(
                        "acct-gmail",
                        "Add Gmail (one click)",
                        BtnStyle::Normal,
                        self.pending.is_none(),
                        cx,
                        |app, cx| app.start_oauth_oneclick(OAuthProvider::Google, cx),
                    ))
                    .child(self.button(
                        "acct-outlook",
                        "Add Outlook (one click)",
                        BtnStyle::Normal,
                        self.pending.is_none(),
                        cx,
                        |app, cx| app.start_oauth_oneclick(OAuthProvider::Microsoft, cx),
                    )),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child("The password is read from the named env var at sync/send time and is not written to accounts.json. Google sign-in uses your own OAuth client: GOOGLE_OAUTH_CLIENT_ID + GOOGLE_OAUTH_SECRET in the env or <profile>/.env, or the fields above. Tokens live in <profile>/oauth.json."),
            );
        div()
            .flex()
            .flex_row()
            .items_stretch()
            .h(px(540.0))
            .rounded_lg()
            .border_1()
            .border_color(p.border)
            .overflow_hidden()
            .child(left)
            .child(right)
            .into_any_element()
    }

    fn addressbook_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let mut body = div().flex().flex_col().gap_3().p_5();
        body = body
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().text_sm().text_color(p.muted).child("Search:"))
                    .child(div().w(px(240.0)).child(self.text_input(
                        FieldId::AddrSearch,
                        "addr-search",
                        false,
                        cx,
                    )))
                    .child(self.button(
                        "addr-import",
                        "Import vCard…",
                        BtnStyle::Normal,
                        true,
                        cx,
                        |app, _cx| {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("vCard", &["vcf"])
                                .pick_file()
                            {
                                if let Ok(text) = std::fs::read_to_string(&path) {
                                    let contacts = AddressBook::from_vcard(&text);
                                    let n = contacts.len();
                                    for c in contacts {
                                        app.address_book.upsert(c);
                                    }
                                    let _ = app.address_book.save(&app.profile_dir.clone());
                                    app.set_status(format!("Imported {} contacts", n));
                                }
                            }
                        },
                    ))
                    .child(self.button(
                        "addr-export",
                        "Export vCard…",
                        BtnStyle::Normal,
                        true,
                        cx,
                        |app, _cx| {
                            if let Some(path) = rfd::FileDialog::new()
                                .set_file_name("addressbook.vcf")
                                .save_file()
                            {
                                let _ = std::fs::write(&path, app.address_book.to_vcard());
                                app.set_status("Address book exported");
                            }
                        },
                    )),
            )
            .child(div().h(px(1.0)).bg(p.border));
        let contacts: Vec<&Contact> = if self.addr_search.trim().is_empty() {
            self.address_book.contacts.iter().collect()
        } else {
            self.address_book.search(&self.addr_search)
        };
        if contacts.is_empty() {
            body = body.child(div().text_sm().text_color(p.muted).child("No contacts."));
        }
        for c in contacts {
            let mut row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .py(px(4.0))
                .border_b_1()
                .border_color(p.border)
                .child(self.avatar(&c.name, 30.0))
                .child(
                    div()
                        .min_w_0()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.fg)
                        .child(c.name.clone()),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .text_color(p.muted)
                        .child(c.emails.join(", ")),
                );
            if !c.phones.is_empty() {
                row = row.child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child(format!("tel {}", c.phones.join(", "))),
                );
            }
            body = body.child(row);
        }
        body = body
            .child(div().h(px(1.0)).bg(p.border))
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child("Add contact"),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .child(div().flex_1().child(self.text_input(
                        FieldId::ContactName,
                        "contact-name",
                        false,
                        cx,
                    )))
                    .child(div().flex_1().child(self.text_input(
                        FieldId::ContactEmail,
                        "contact-email",
                        false,
                        cx,
                    )))
                    .child(div().flex_1().child(self.text_input(
                        FieldId::ContactPhone,
                        "contact-phone",
                        false,
                        cx,
                    )))
                    .child(self.button(
                        "contact-add",
                        "Add",
                        BtnStyle::Primary,
                        true,
                        cx,
                        |app, _cx| {
                            if !app.contact_email.trim().is_empty() {
                                app.address_book.upsert(Contact {
                                    id: String::new(),
                                    name: if app.contact_name.trim().is_empty() {
                                        app.contact_email.clone()
                                    } else {
                                        app.contact_name.trim().to_string()
                                    },
                                    emails: vec![app.contact_email.trim().to_string()],
                                    phones: if app.contact_phone.trim().is_empty() {
                                        vec![]
                                    } else {
                                        vec![app.contact_phone.trim().to_string()]
                                    },
                                    org: None,
                                    notes: None,
                                });
                                let _ = app.address_book.save(&app.profile_dir.clone());
                                app.set_status("Contact saved");
                                app.contact_name.clear();
                                app.contact_email.clear();
                                app.contact_phone.clear();
                            }
                        },
                    )),
            );
        self.overlay_shell("Address Book", 680.0, 600.0, cx, body.into_any_element())
    }

    fn toggle_row(
        &self,
        id: &'static str,
        label: &str,
        desc: &str,
        value: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut RustbirdApp, &mut Context<RustbirdApp>) + 'static,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .rounded_lg()
            .px(px(12.0))
            .py(px(9.0))
            .hover(|s| s.bg(p.hover))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(1.0))
                    .child(div().text_sm().text_color(p.fg).child(label.to_string()))
                    .when(!desc.is_empty(), |d| {
                        d.child(div().text_xs().text_color(p.muted).child(desc.to_string()))
                    }),
            )
            .child(Switch::new(id).checked(value).on_change(cx.listener(
                move |app, _checked, _window, cx| {
                    f(app, cx);
                    cx.notify();
                },
            )))
            .into_any_element()
    }

    fn settings_section(p: &Palette, title: &str) -> gpui::AnyElement {
        div()
            .pt(px(6.0))
            .pb(px(2.0))
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.fg)
            .child(title.to_string())
            .into_any_element()
    }

    /// Background-sync interval picker (Thunderbird's biff interval).
    fn sync_interval_row(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let current = self.settings.sync_interval_minutes;
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .px(px(12.0))
            .py(px(9.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(div().text_sm().text_color(p.fg).child("Background sync"))
                    .child(div().text_xs().text_color(p.muted).child("Check every account for new messages on a timer; new mail raises a desktop notification.")),
            );
        for (minutes, label) in [
            (0u32, "Off"),
            (5, "5 min"),
            (10, "10 min"),
            (15, "15 min"),
            (30, "30 min"),
            (60, "60 min"),
        ] {
            let id = match minutes {
                0 => "sync-interval-off",
                5 => "sync-interval-5",
                10 => "sync-interval-10",
                15 => "sync-interval-15",
                30 => "sync-interval-30",
                _ => "sync-interval-60",
            };
            row = row.child(self.chip(
                id,
                label,
                current == minutes,
                cx,
                move |app, cx| app.set_sync_interval(minutes, cx),
            ));
        }
        row.into_any_element()
    }

    fn settings_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let s = &self.settings;
        let junk_counts = {
            let f = SpamFilter::load(&self.profile_dir);
            (f.ham_msgs, f.spam_msgs)
        };
        let current = self.settings_section;

        // Left category sidebar (Thunderbird-style Settings navigation).
        let mut sidebar = div()
            .flex()
            .flex_col()
            .w(px(210.0))
            .flex_none()
            .h_full()
            .bg(p.sidebar)
            .border_r_1()
            .border_color(p.border)
            .py(px(12.0))
            .px(px(8.0))
            .gap(px(2.0))
            .child(
                div()
                    .px(px(10.0))
                    .pb(px(6.0))
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.muted)
                    .child("SETTINGS"),
            );
        for sec in SettingsSection::ALL {
            let active = current == sec;
            sidebar = sidebar.child(
                div()
                    .id(SharedString::from(format!("settings-nav-{:?}", sec)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(10.0))
                    .h(px(32.0))
                    .flex_none()
                    .rounded_md()
                    .cursor_pointer()
                    .when(active, |d| d.bg(p.accent.opacity(0.14)))
                    .when(!active, |d| d.hover(|st| st.bg(p.hover)))
                    .on_click(cx.listener(move |app, _ev, _w, cx| {
                        app.settings_section = sec;
                        cx.notify();
                    }))
                    .child(
                        Icon::new(sec.icon())
                            .size(px(15.0))
                            .text_color(if active { p.accent } else { p.muted }),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if active { p.accent } else { p.fg })
                            .child(sec.label()),
                    ),
            );
        }

        let mut body = div()
            .flex()
            .flex_col()
            .gap_2()
            .px(px(24.0))
            .py(px(16.0))
            .w_full();

        match current {
            SettingsSection::General => {
                body = body
                    .child(Self::settings_section(&p, "General"))
                    .child(self.toggle_row("set-mark-read", "Mark messages as read when opened", "Selecting a message clears its unread flag.", s.mark_read_on_open, cx, |app, _cx| {
                        app.settings.mark_read_on_open = !app.settings.mark_read_on_open;
                        app.save_settings();
                    }))
                    .child(self.toggle_row("set-confirm-delete", "Confirm before deleting", "Ask for confirmation before a message is moved to Trash.", s.confirm_delete, cx, |app, _cx| {
                        app.settings.confirm_delete = !app.settings.confirm_delete;
                        app.save_settings();
                    }))
                    .child(self.toggle_row("set-auto-sync", "Sync on startup", "Get Messages runs once when the app opens.", s.auto_sync_on_startup, cx, |app, _cx| {
                        app.settings.auto_sync_on_startup = !app.settings.auto_sync_on_startup;
                        if app.settings.auto_sync_on_startup {
                            app.auto_sync_done = false;
                        }
                        app.save_settings();
                    }))
                    .child(self.sync_interval_row(cx))
                    .child(self.toggle_row("set-html-default", "Show HTML source by default", "Expand the HTML source block in the reading pane.", s.show_html_default, cx, |app, _cx| {
                        app.settings.show_html_default = !app.settings.show_html_default;
                        app.show_html_source = app.settings.show_html_default;
                        app.save_settings();
                    }))
                    .child(self.toggle_row("set-body-plain", "Show HTML mail as plain text", "Thunderbird's Plain Text body view: ignore the HTML part of multipart mail. Plain-text-only mail is unchanged.", s.body_as_plain_text, cx, |app, _cx| {
                        app.settings.body_as_plain_text = !app.settings.body_as_plain_text;
                        app.reading_cache = None;
                        app.save_settings();
                    }));
            }
            SettingsSection::Appearance => {
                body = body
                    .child(Self::settings_section(&p, "Appearance"))
                    .child(
                        div().flex().flex_row().items_center().gap_3().px(px(12.0)).py(px(9.0))
                            .child(div().flex_1().min_w_0().flex().flex_col().gap(px(1.0))
                                .child(div().text_sm().text_color(p.fg).child("Theme"))
                                .child(div().text_xs().text_color(p.muted).child("System follows your OS appearance; Light and Dark always use that mode.")))
                            .child(self.chip("theme-system", "System", s.theme == ThemePref::System, cx, |app, cx| app.set_theme_pref(ThemePref::System, cx)))
                            .child(self.chip("theme-light", "Light", s.theme == ThemePref::Light, cx, |app, cx| app.set_theme_pref(ThemePref::Light, cx)))
                            .child(self.chip("theme-dark", "Dark", s.theme == ThemePref::Dark, cx, |app, cx| app.set_theme_pref(ThemePref::Dark, cx))),
                    );
            }
            SettingsSection::Junk => {
                body = body
                    .child(Self::settings_section(&p, "Junk filtering"))
                    .child(self.toggle_row("set-junk-filter", "Filter junk mail automatically", "Adaptive filter on new mail: messages scoring 90%+ spam move to Junk. Needs ~100 Junk and ~100 Not-Junk marks to activate; address-book senders are never junked.", s.junk_filter_enabled, cx, |app, _cx| {
                        app.settings.junk_filter_enabled = !app.settings.junk_filter_enabled;
                        app.save_settings();
                    }))
                    .child(self.toggle_row("set-idle-watch", "Push mail (IMAP IDLE)", "Watch INBOX with IMAP IDLE and sync automatically when new mail arrives. Takes effect immediately.", s.idle_watch_enabled, cx, |app, _cx| {
                        app.settings.idle_watch_enabled = !app.settings.idle_watch_enabled;
                        if app.settings.idle_watch_enabled {
                            app.start_idle_watcher();
                        } else {
                            app.idle_rx = None;
                        }
                        app.save_settings();
                    }))
                    .child(
                        div().flex().flex_row().items_center().gap_3().px(px(12.0)).py(px(9.0))
                            .child(div().flex_1().min_w_0().flex().flex_col().gap(px(1.0))
                                .child(div().text_sm().text_color(p.fg).child("Junk training data"))
                                .child(div().text_xs().text_color(p.muted).child(format!("{} ham / {} spam messages trained.", junk_counts.0, junk_counts.1))))
                            .child(self.button("set-junk-reset", "Reset.", BtnStyle::Normal, true, cx, |app, _cx| {
                                let mut filter = SpamFilter::load(&app.profile_dir);
                                filter.reset();
                                let _ = filter.save(&app.profile_dir);
                                app.set_status("Junk training data reset");
                            })),
                    );
            }
            SettingsSection::AgentAccess => {
                body = body
                    .child(Self::settings_section(&p, "Agent access (MCP)"))
                    .child(self.toggle_row("set-mcp", "Enable MCP server", &format!("Let AI agents search mail and calendar events over http://127.0.0.1:{}/mcp. Read-only, this device only; edit mcp_port in settings.json to change the port.", s.mcp_port), s.mcp_enabled, cx, |app, _cx| {
                        app.settings.mcp_enabled = !app.settings.mcp_enabled;
                        if app.settings.mcp_enabled {
                            app.start_mcp();
                        } else {
                            app.stop_mcp();
                            app.set_status("MCP server stopped");
                        }
                        app.save_settings();
                    }));
            }
            SettingsSection::Accounts => {
                body = body
                    .child(Self::settings_section(&p, "Accounts"))
                    .child(div().px(px(12.0)).py(px(4.0)).child(self.accounts_body(cx)));
            }
            SettingsSection::ProfileBackup => {
                body = body
                    .child(Self::settings_section(&p, "Profile"))
                    .child(
                        div().flex().flex_row().items_center().gap_3().px(px(12.0)).py(px(9.0))
                            .child(div().flex_1().min_w_0().flex().flex_col().gap(px(1.0))
                                .child(div().text_sm().text_color(p.fg).child("Profile folder"))
                                .child(div().text_xs().text_color(p.muted).child(self.profile_dir.display().to_string())))
                            .child(self.button("set-import-mbox", "Import mbox.", BtnStyle::Normal, true, cx, |app, _cx| app.import_mbox()))
                            .child(self.button("set-export-mbox", "Export folder as mbox.", BtnStyle::Normal, true, cx, |app, _cx| app.export_folder()))
                            .child(self.button("set-about", "About Rustbird.", BtnStyle::Quiet, true, cx, |app, _cx| {
                                app.show_settings = false;
                                app.show_about = true;
                            })),
                    )
                    .child(Self::settings_section(&p, "Backup (AES-256-GCM obfuscation)"))
                    .child(
                        div().flex().flex_col().gap_2().px(px(12.0)).py(px(9.0))
                            .child(div().text_sm().text_color(p.fg).child("Settings and accounts backup"))
                            .child(div().text_xs().text_color(p.muted).child("Export settings, accounts, contacts and saved passwords into one encrypted file (mail and calendar data are not included). Files are written as opaque binary with no identifying header, extension or format name, and Save As suggests a random alphanumeric name with random length so a found file does not reveal what it is. Standalone keeps the scrambled key inside the file, so import needs nothing else. Separate key generates a random key written to a separate opaque file with its own random name - save both files, because import needs the key."))
                            .child(
                                div().flex().flex_row().items_center().gap_2()
                                    .child(self.button("set-backup-standalone", "Export standalone (key inside).", BtnStyle::Normal, true, cx, |app, cx| app.backup_export(true, cx)))
                                    .child(self.button("set-backup-separate", "Export with separate key.", BtnStyle::Normal, true, cx, |app, cx| app.backup_export(false, cx)))
                                    .child(div().flex_1())
                                    .child(self.button("set-backup-import", "Import.", BtnStyle::Normal, true, cx, |app, cx| app.backup_import(cx))),
                            ),
                    );
            }
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(p.surface)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .px(px(22.0))
                    .h(px(54.0))
                    .flex_none()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .flex_1()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.fg)
                            .child("Settings"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(current.label()),
                    )
                    .child(self.button("settings-close", "Done", BtnStyle::Quiet, true, cx, |app, _cx| {
                        app.show_settings = false;
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(sidebar)
                    .child(
                        div()
                            .id("settings-pane-scroll")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.overlay_scroll)
                            .child(body),
                    ),
            )
            .into_any_element()
    }

    fn confirm_delete_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let subject = self
            .message
            .as_ref()
            .map(|m| {
                if m.subject.is_empty() {
                    "(no subject)".to_string()
                } else {
                    truncate(&m.subject, 80)
                }
            })
            .unwrap_or_default();
        let body = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child("Delete this message?"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(p.muted)
                    .child(format!("“{}” will be moved to Trash.", subject)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .justify_end()
                    .pt(px(6.0))
                    .child(self.button(
                        "confirm-delete-cancel",
                        "Cancel",
                        BtnStyle::Normal,
                        true,
                        cx,
                        |app, _cx| app.confirm_delete = false,
                    ))
                    .child(self.button(
                        "confirm-delete-yes",
                        "Delete",
                        BtnStyle::Danger,
                        true,
                        cx,
                        |app, _cx| {
                            app.confirm_delete = false;
                            app.act_selected_confirmed("delete", true);
                        },
                    )),
            );
        self.overlay_shell("Delete Message", 440.0, 240.0, cx, body.into_any_element())
    }

    fn about_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let body = div()
            .flex()
            .flex_col()
            .items_center()
            .gap_3()
            .p_8()
            .child(app_icon("app-icon-about", 56.0, 12.0))
            .child(
                div()
                    .text_xl()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child("Rustbird"),
            )
            .child(div().text_sm().text_color(p.muted).child(
                "A mail client in Rust — an independent reimplementation of a desktop mail engine.",
            ))
            .child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child(format!("Profile: {}", self.profile_dir.display())),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child(format!("Accounts: {}", self.profile.accounts.len())),
            );
        self.overlay_shell("About Rustbird", 440.0, 360.0, cx, body.into_any_element())
    }
}

impl Render for RustbirdApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mailto = self.pending_mailto.lock().ok().and_then(|mut m| m.take());
        if let Some(mailto) = mailto {
            self.compose_mailto(&mailto);
        }
        if !self.next_frame_armed {
            self.next_frame_armed = true;
            let entity = cx.weak_entity();
            window.on_next_frame(move |_window, cx| {
                let _ = entity.update(cx, |app, cx| {
                    app.first_frame_rendered = true;
                    if app.poll_pending(cx) {
                        cx.notify();
                    }
                });
            });
        }
        self.sync_inputs(window, cx);
        if self.settings.auto_sync_on_startup && !self.auto_sync_done {
            self.auto_sync_done = true;
            if !self.profile.accounts.is_empty() {
                self.start_sync(cx, true);
            }
        }
        // Resolve the theme preference against the live window appearance
        // (System follows OS light/dark changes while running). Guarded by
        // `applied_mode` so the refresh Theme::change triggers cannot loop.
        let want_mode = self.settings.theme.resolve(window.appearance());
        if self.applied_mode != Some(want_mode) {
            self.applied_mode = Some(want_mode);
            apply_theme_mode(want_mode, self.settings.theme, cx);
        }
        // Calendar VALARM reminders: sweep every 30 seconds.
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if now_secs - self.last_reminder_check >= 30 {
            self.last_reminder_check = now_secs;
            self.cal_check_reminders(now_secs);
        }
        // Dock icon badge mirrors the unread Inbox count.
        let dock = (self.inbox_unread() > 0).then(|| self.inbox_unread().to_string());
        if dock != self.dock_badge {
            set_dock_badge(dock.as_deref());
            self.dock_badge = dock;
        }
        let overlay_kind: u8 = if self.pdf_editor.is_some() {
            8
        } else if self.compose.is_some() {
            1
        } else if self.confirm_delete {
            2
        } else if self.show_accounts {
            3
        } else if self.show_addrbook {
            4
        } else if self.show_settings {
            5
        } else if self.show_event_editor {
            6
        } else if self.show_about {
            7
        } else {
            0
        };
        if overlay_kind != self.overlay_prev {
            self.overlay_prev = overlay_kind;
            self.overlay_scroll
                .set_offset(gpui::Point { x: px(0.0), y: px(0.0) });
        }
        let p = palette(cx);
        let main = if self.show_settings {
            self.settings_overlay(cx)
        } else {
            let content = match self.view {
                AppView::Mail => div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .child(self.message_list(cx))
                            .child(self.reading_pane(window, cx)),
                    )
                    .into_any_element(),
                AppView::Calendar => self.calendar_view(cx),
            };
            match self.view {
                AppView::Mail => div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .child(self.folder_pane(cx))
                    .child(content)
                    .into_any_element(),
                AppView::Calendar => div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .child(content)
                    .into_any_element(),
            }
        };
        let mut root = div()
            .id("root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|app, ev: &KeyDownEvent, window, cx| {
                let focused_input = app.focused_field(window, cx).is_some();
                app.handle_root_key(ev, focused_input, window, cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(p.surface)
            .text_color(p.fg)
            .child(self.title_bar(cx));
        // Overlays live below the title bar. The search box in the title bar
        // would otherwise take clicks that belong to the overlay header.
        let mut content_area = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(self.toolbar(cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(main)
                            .child(self.status_bar(&p)),
                    ),
            );
        if self.pdf_editor.is_some() {
            content_area = content_area.child(self.pdf_editor_overlay(cx));
        } else if self.compose.is_some() {
            content_area = content_area.child(self.compose_overlay(cx));
        } else if self.confirm_delete {
            content_area = content_area.child(self.confirm_delete_overlay(cx));
        } else if self.show_accounts {
            content_area = content_area.child(self.accounts_overlay(cx));
        } else if self.show_addrbook {
            content_area = content_area.child(self.addressbook_overlay(cx));
        } else if self.show_event_editor {
            content_area = content_area.child(self.event_editor_overlay(cx));
        } else if self.show_about {
            content_area = content_area.child(self.about_overlay(cx));
        }
        root = root.child(content_area);
        root
    }
}

/// Desktop-notification title/body for a background sync's new mail:
/// one line per account that received mail.
fn new_mail_notification(new_mail: &[(String, usize)]) -> (String, String) {
    let total: usize = new_mail.iter().map(|(_, n)| n).sum();
    let title = if total == 1 {
        "Rustbird — 1 new message".to_string()
    } else {
        format!("Rustbird — {total} new messages")
    };
    let body = if new_mail.len() == 1 {
        new_mail[0].0.clone()
    } else {
        new_mail
            .iter()
            .map(|(account, n)| format!("{account}: {n}"))
            .collect::<Vec<_>>()
            .join(" · ")
    };
    (title, body)
}

/// macOS platform glue driven through libobjc directly (GPUI 0.3
/// exposes neither a dock-badge nor a notification API): the Dock
/// badge and new-mail notifications. No-op elsewhere.
#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{c_char, c_void, CString};

    // Fixed (non-variadic) prototypes: on Darwin arm64 a variadic call
    // passes trailing args on the stack, but objc_msgSend reads them
    // from registers — calling it variadic segfaults.
    type MsgSend0 = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type MsgSend1 = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void;
    /// (recv, sel, NSUInteger, ptr) — requestAuthorizationWithOptions:completionHandler:
    type MsgSend2 =
        unsafe extern "C" fn(*mut c_void, *mut c_void, usize, *mut c_void) -> *mut c_void;
    /// (recv, sel, ptr, ptr) — addNotificationRequest:withCompletionHandler:
    type MsgSend2Ptr =
        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> *mut c_void;
    /// (recv, sel, ptr, ptr, ptr) — requestWithIdentifier:content:trigger:
    type MsgSend3 = unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
    ) -> *mut c_void;

    #[link(name = "Foundation", kind = "framework")]
    #[link(name = "objc", kind = "dylib")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn dlopen(filename: *const c_char, flag: i32) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        static _NSConcreteStackBlock: c_void;
    }

    /// Resolved objc_msgSend + class/selector/NSString helpers.
    struct Objc {
        send0: MsgSend0,
        send1: MsgSend1,
        send2: MsgSend2,
        send2ptr: MsgSend2Ptr,
        send3: MsgSend3,
    }

    impl Objc {
        fn load() -> Option<Objc> {
            // Resolve objc_msgSend via dlopen/dlsym instead of declaring it:
            // a `fn() -> !` declaration lets LTO assume noreturn when the
            // address folds to a fixed-prototype call (segfaulted release),
            // and dlsym(RTLD_DEFAULT) misses libobjc (loaded RTLD_LOCAL).
            const RTLD_NOW: i32 = 2;
            let lib = unsafe { dlopen(c"/usr/lib/libobjc.A.dylib".as_ptr().cast(), RTLD_NOW) };
            if lib.is_null() {
                return None;
            }
            let addr = unsafe { dlsym(lib, c"objc_msgSend".as_ptr().cast()) };
            if addr.is_null() {
                return None;
            }
            Some(Objc {
                send0: unsafe { std::mem::transmute(addr) },
                send1: unsafe { std::mem::transmute(addr) },
                send2: unsafe { std::mem::transmute(addr) },
                send2ptr: unsafe { std::mem::transmute(addr) },
                send3: unsafe { std::mem::transmute(addr) },
            })
        }

        fn sel(&self, s: &[u8]) -> *mut c_void {
            unsafe { sel_registerName(s.as_ptr().cast()) }
        }

        fn class(&self, name: &[u8]) -> *mut c_void {
            unsafe { objc_getClass(name.as_ptr().cast()) }
        }

        /// `UNUserNotificationCenter.currentNotificationCenter`. Requires a
        /// bundle identifier: the bare dev binary (target/release/rustbird-gui,
        /// not inside a .app) has none and the call throws
        /// NSInternalInconsistencyException. Null when unbundled.
        fn notification_center(&self) -> *mut c_void {
            unsafe {
                let bundle_cls = self.class(b"NSBundle\0");
                if bundle_cls.is_null() {
                    return std::ptr::null_mut();
                }
                let main = (self.send0)(bundle_cls, self.sel(b"mainBundle\0"));
                if main.is_null() {
                    return std::ptr::null_mut();
                }
                let id = (self.send0)(main, self.sel(b"bundleIdentifier\0"));
                if id.is_null() {
                    return std::ptr::null_mut();
                }
                let center_cls = self.class(b"UNUserNotificationCenter\0");
                if center_cls.is_null() {
                    return std::ptr::null_mut();
                }
                (self.send0)(center_cls, self.sel(b"currentNotificationCenter\0"))
            }
        }

        /// NSString for a Rust string (autoreleased; read-only use).
        fn ns_string(&self, s: &str) -> *mut c_void {
            let Ok(ctext) = CString::new(s) else {
                return std::ptr::null_mut();
            };
            let ns_cls = self.class(b"NSString\0");
            if ns_cls.is_null() {
                return std::ptr::null_mut();
            }
            unsafe {
                (self.send1)(
                    ns_cls,
                    self.sel(b"stringWithUTF8String:\0"),
                    ctext.as_ptr() as *mut c_void,
                )
            }
        }
    }

    /// Request UNUserNotificationCenter authorization (alert + sound +
    /// badge) once: macOS hides NSDockTile.badgeLabel for bundles
    /// authorized without .badge, and GPUI's own system-notification
    /// request is Alert|Sound only (anomalyco/rune#1305).
    fn request_notification_auth(o: &Objc) {
        static AUTH_ONCE: std::sync::Once = std::sync::Once::new();
        AUTH_ONCE.call_once(|| {
            unsafe extern "C" fn on_authorized(
                _blk: *const c_void,
                _granted: bool,
                _err: *mut c_void,
            ) {
            }
            #[repr(C)]
            struct BlockDesc {
                reserved: usize,
                size: usize,
            }
            #[repr(C)]
            struct Block {
                isa: *const c_void,
                flags: i32,
                reserved: i32,
                invoke: usize,
                desc: *const BlockDesc,
            }
            static DESC: BlockDesc = BlockDesc {
                reserved: 0,
                size: std::mem::size_of::<Block>(),
            };
            let mut blk = Block {
                isa: std::ptr::addr_of!(_NSConcreteStackBlock),
                flags: 0,
                reserved: 0,
                invoke: on_authorized as *const () as usize,
                desc: &DESC,
            };
            let center = o.notification_center();
            if center.is_null() {
                return;
            }
            // UNAuthorizationOptionBadge|Sound|Alert = 1|2|4
            unsafe {
                (o.send2)(
                    center,
                    o.sel(b"requestAuthorizationWithOptions:completionHandler:\0"),
                    7,
                    &mut blk as *mut Block as *mut c_void,
                )
            };
        });
    }

    /// macOS Dock badge (app-icon count): drive `NSApp.dockTile.badgeLabel`.
    pub fn set_dock_badge(label: Option<&str>) {
        let Some(o) = Objc::load() else {
            return;
        };
        if label.is_some() {
            request_notification_auth(&o);
        }
        let app_cls = o.class(b"NSApplication\0");
        if app_cls.is_null() {
            return;
        }
        let app = unsafe { (o.send0)(app_cls, o.sel(b"sharedApplication\0")) };
        let tile = unsafe { (o.send0)(app, o.sel(b"dockTile\0")) };
        if tile.is_null() {
            return;
        }
        let set_badge = o.sel(b"setBadgeLabel:\0");
        match label {
            Some(text) => {
                let ns = o.ns_string(text);
                if !ns.is_null() {
                    unsafe {
                        (o.send1)(
                            tile,
                            o.sel(b"setShowsApplicationBadge:\0"),
                            std::ptr::dangling_mut::<c_void>(),
                        );
                        (o.send1)(tile, set_badge, ns);
                    }
                }
            }
            None => unsafe { (o.send1)(tile, set_badge, std::ptr::null_mut()); },
        }
        unsafe { (o.send0)(tile, o.sel(b"display\0")) };
    }

    /// Post a new-mail notification. Fixed identifier: a later post
    /// replaces the previous one instead of stacking.
    pub fn post_new_mail_notification(title: &str, body: &str) {
        let Some(o) = Objc::load() else {
            return;
        };
        request_notification_auth(&o);
        unsafe {
            // content = [[UNMutableNotificationContent alloc] init]
            let cls = o.class(b"UNMutableNotificationContent\0");
            if cls.is_null() {
                return;
            }
            let content = (o.send0)(cls, o.sel(b"alloc\0"));
            if content.is_null() {
                return;
            }
            let content = (o.send0)(content, o.sel(b"init\0"));
            if content.is_null() {
                return;
            }
            let title_ns = o.ns_string(title);
            let body_ns = o.ns_string(body);
            if title_ns.is_null() || body_ns.is_null() {
                return;
            }
            (o.send1)(content, o.sel(b"setTitle:\0"), title_ns);
            (o.send1)(content, o.sel(b"setBody:\0"), body_ns);
            // Default notification sound.
            let sound_cls = o.class(b"UNNotificationSound\0");
            if !sound_cls.is_null() {
                let sound = (o.send0)(sound_cls, o.sel(b"defaultSound\0"));
                if !sound.is_null() {
                    (o.send1)(content, o.sel(b"setSound:\0"), sound);
                }
            }
            // request = [UNNotificationRequest requestWithIdentifier:content:trigger:]
            let req_cls = o.class(b"UNNotificationRequest\0");
            if req_cls.is_null() {
                return;
            }
            let request = (o.send3)(
                req_cls,
                o.sel(b"requestWithIdentifier:content:trigger:\0"),
                o.ns_string("rustbird-new-mail"),
                content,
                std::ptr::null_mut(),
            );
            if request.is_null() {
                return;
            }
            let center = o.notification_center();
            if center.is_null() {
                return;
            }
            (o.send2ptr)(
                center,
                o.sel(b"addNotificationRequest:withCompletionHandler:\0"),
                request,
                std::ptr::null_mut(),
            );
        }
    }
}

#[cfg(target_os = "macos")]
fn set_dock_badge(label: Option<&str>) {
    macos::set_dock_badge(label)
}

#[cfg(target_os = "macos")]
fn post_new_mail_notification(title: &str, body: &str) {
    macos::post_new_mail_notification(title, body)
}

#[cfg(not(target_os = "macos"))]
fn set_dock_badge(_label: Option<&str>) {}

#[cfg(not(target_os = "macos"))]
fn post_new_mail_notification(_title: &str, _body: &str) {}

fn open_main_window(profile_dir: PathBuf, cx: &mut App, startup_rx: Option<Receiver<StartupData>>) {
    let bounds = Bounds::centered(None, size(px(1100.0), px(720.0)), cx);
    gpui_kit::open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(gpui::TitlebarOptions {
                title: Some(SharedString::from("Rustbird")),
                ..TitleBar::title_bar_options()
            }),
            ..TitleBar::window_options()
        },
        cx,
        |window, cx| {
            cx.new(|cx| {
                let mut app = RustbirdApp::new(profile_dir, cx, startup_rx);
                app.init_inputs(window, cx);
                app
            })
        },
    )
    .detach_and_log_err(cx);
}

fn main() {
    let mut profile_arg: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--profile" {
            profile_arg = args.next().map(PathBuf::from);
        }
    }
    let profile_dir = resolve_profile_dir(profile_arg.as_deref());
    // No quit-mode override: GPUI's platform default applies (macOS keeps
    // the app running when the last window closes; elsewhere it quits).
    // macOS can therefore sit windowless, so reopen on Dock activation.
    let app = gpui_kit::application().with_assets(AppAssets);
    // Start the folder/meta scan now — after platform construction
    // (whose AppKit first-touch the scan workers would contend with)
    // but before `run()` creates the window — so the data is ready
    // when the first frame lands instead of ~100 ms after it.
    // `Store::init` here only creates the default folder skeleton on
    // a fresh profile; `RustbirdApp::new` re-runs it as a no-op.
    let early_store = Store::new(profile_dir.join("Mail"));
    let _ = early_store.init();
    let preferred_folder = Profile::load(&profile_dir)
        .accounts
        .first()
        .map(|a| format!("{}/{}", a.folder_prefix(), FOLDER_INBOX))
        .unwrap_or_else(|| FOLDER_INBOX.to_string());
    let startup_rx = spawn_startup_load(early_store, profile_dir.clone(), preferred_folder);
    let reopen_profile = profile_dir.clone();
    app.on_reopen(move |cx: &mut App| {
        if cx.windows().is_empty() {
            open_main_window(reopen_profile.clone(), cx, None);
            cx.activate(true);
        }
    });
    app.run(|cx: &mut App| {
        gpui_kit::init(cx);
        gpui_kit::component::theme::Theme::update(cx, |theme| {
            theme.primary = rgb(0x0060df).into();
            theme.button_primary = rgb(0x0060df).into();
            theme.button_primary_hover = rgb(0x0053c2).into();
            theme.button_primary_active = rgb(0x004bb0).into();
        });
        open_main_window(profile_dir, cx, Some(startup_rx));
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_parse() {
        assert_eq!(
            endpoint("mail.example.com:993", 143),
            ("mail.example.com".into(), 993)
        );
        assert_eq!(
            endpoint("mail.example.com", 143),
            ("mail.example.com".into(), 143)
        );
        assert_eq!(
            endpoint("  mail.example.com:465 ", 587).0,
            "mail.example.com"
        );
    }

    #[test]
    fn server_from_skips_empty() {
        assert!(server_from("", "u", Security::Tls, 993, "").is_none());
        let c = server_from("h:123", "u", Security::Tls, 993, "PW").unwrap();
        assert_eq!(c.port, 123);
        assert_eq!(c.password_env.as_deref(), Some("PW"));
        let c2 = server_from("h", "u", Security::Plain, 143, "").unwrap();
        assert_eq!(c2.password_env, None);
    }

    #[test]
    fn date_friendly_formats() {
        assert_eq!(date_friendly(None), "");
        assert_eq!(date_friendly(Some(0)), "1970-01-01");
        let now = today_days() * 86400 + 13 * 3600 + 5 * 60;
        assert_eq!(date_friendly(Some(now)), "13:05");
    }

    #[test]
    fn wrap_line_cases() {
        // Short lines untouched.
        assert_eq!(
            wrap_line("hello world", 48.0),
            vec!["hello world".to_string()]
        );
        // Soft wrap at whitespace, no chunk exceeds the budget.
        let lines = wrap_line("one two three four five six seven eight nine ten", 10.0);
        assert!(lines.len() > 1);
        for l in &lines {
            assert!(
                l.chars().map(char_em).sum::<f32>() <= 10.0,
                "chunk over budget: {l:?}"
            );
            assert!(
                !l.starts_with(' ') && !l.ends_with(' '),
                "chunk has edge space: {l:?}"
            );
        }
        // Overlong unbreakable token hard-breaks.
        let token = "X".repeat(100);
        let lines = wrap_line(&token, 20.0);
        assert!(lines.len() >= 4, "lines: {}", lines.len());
        assert_eq!(lines.join(""), token);
        // Tab expands; leading quote indent survives the first chunk.
        assert_eq!(wrap_line("a\tb", 48.0), vec!["a    b".to_string()]);
        let quoted = wrap_line("> some quite long quoted text that goes on and on", 12.0);
        assert!(quoted[0].starts_with("> "), "quoted: {quoted:?}");
        // Empty stays empty (caller renders a blank line).
        assert_eq!(wrap_line("", 10.0), vec![String::new()]);
    }

    #[test]
    fn link_ranges_cases() {
        let text = "see <https://example.com/a?b=1>. and www.example.org/x, then http://x.io!";
        let ranges: Vec<String> = html_view::find_urls(text)
            .iter()
            .map(|(r, _)| text[r.clone()].to_string())
            .collect();
        assert_eq!(
            ranges,
            vec![
                "https://example.com/a?b=1",
                "www.example.org/x",
                "http://x.io"
            ]
        );
        assert!(html_view::find_urls("no links here").is_empty());
    }

    #[test]
    fn ellipsize_cases() {
        // Fits: untouched.
        assert_eq!(ellipsize("short", 20.0), "short");
        assert_eq!(ellipsize("", 20.0), "");
        // Cut: ends with ellipsis, result within budget, prefix preserved.
        let long = "Anthropic <no-reply-XOVLGTwwaZRTLynba-gg@anthropic.com>";
        let cut = ellipsize(long, 15.0);
        assert!(cut.ends_with('…'), "cut: {cut:?}");
        assert!(long.starts_with(cut.trim_end_matches('…')), "cut: {cut:?}");
        assert!(
            cut.chars().map(char_em).sum::<f32>() <= 15.0,
            "cut over budget: {cut:?}"
        );
        // Budget smaller than one char + ellipsis: still just the ellipsis.
        assert_eq!(ellipsize("hello", 0.4), "…");
    }

    #[test]
    fn theme_pref_resolves_and_defaults() {
        assert_eq!(
            ThemePref::System.resolve(WindowAppearance::Dark),
            ThemeMode::Dark
        );
        assert_eq!(
            ThemePref::System.resolve(WindowAppearance::Light),
            ThemeMode::Light
        );
        assert_eq!(
            ThemePref::Dark.resolve(WindowAppearance::Light),
            ThemeMode::Dark
        );
        assert_eq!(
            ThemePref::Light.resolve(WindowAppearance::Dark),
            ThemeMode::Light
        );
        // settings.json written before the theme field existed: System.
        let old = r#"{"mark_read_on_open":true,"confirm_delete":true,"auto_sync_on_startup":false,"show_html_default":false}"#;
        let s: GuiSettings = serde_json::from_str(old).unwrap();
        assert_eq!(s.theme, ThemePref::System);
        // MCP defaults off on the default port for pre-MCP settings files.
        assert!(!s.mcp_enabled);
        assert!(!s.body_as_plain_text);
        assert!(s.junk_filter_enabled);
        assert_eq!(s.mcp_port, rustbird_mcp::DEFAULT_HTTP_PORT);
        // Background sync defaults to Thunderbird's 10-minute interval.
        assert_eq!(s.sync_interval_minutes, 10);
    }

    #[test]
    fn sync_interval_parses() {
        let s: GuiSettings = serde_json::from_str(
            r#"{"mark_read_on_open":true,"confirm_delete":true,"auto_sync_on_startup":false,"show_html_default":false,"sync_interval_minutes":10}"#,
        )
        .unwrap();
        assert_eq!(s.sync_interval_minutes, 10);
    }

    #[test]
    fn new_mail_notification_text() {
        let (title, body) = new_mail_notification(&[("alice@gmail.com".to_string(), 3usize)]);
        assert_eq!(title, "Rustbird — 3 new messages");
        assert_eq!(body, "alice@gmail.com");

        let (title, body) = new_mail_notification(&[("a@x.com".to_string(), 1usize)]);
        assert_eq!(title, "Rustbird — 1 new message");
        assert_eq!(body, "a@x.com");

        let (title, body) = new_mail_notification(&[
            ("a@x.com".to_string(), 2usize),
            ("b@y.com".to_string(), 1usize),
        ]);
        assert_eq!(title, "Rustbird — 3 new messages");
        assert_eq!(body, "a@x.com: 2 · b@y.com: 1");
    }
}
