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

// Release builds on Windows are GUI-subsystem apps (no console window).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod calendar_view;
mod compose;
mod filters_view;
mod html_view;
mod remote_images;
mod tags_view;

// GPUI Kit re-exports GPUI at its root; aliasing it as `gpui` keeps every
// existing `gpui::` path (and GPUI macro output) resolving to Kit's GPUI.
extern crate gpui_kit as gpui;

use calendar_view::CalMode;
use compose::*;
use gpui::{
    div, hsla, img, prelude::FluentBuilder, px, rgb, size, App, AppContext, Bounds, Context,
    Entity, FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement, IntoElement,
    KeyDownEvent, ObjectFit, ParentElement, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, Subscription, TaskExt, Window,
    WindowAppearance, WindowBounds, WindowOptions,
};
use gpui_kit::assets::IconName as KitIcon;
use gpui_kit::component::{
    avatar::Avatar,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    menu::ContextMenuExt,
    switch::Switch,
    theme::{Theme, ThemeConfig, ThemeMode},
    ActiveTheme, Disableable, Icon, Sizable, TitleBar,
};
use rustbird_app::sync::{CalendarSync, SyncEvent, SyncOptions};
use rustbird_calendar::{imip, CalendarEvent, CalendarStore, StoredCalendar};
use rustbird_core::*;
use rustbird_store::Store;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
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

// ---------------------------------------------------------------- commands
/// Menu-bar commands. Each is an Action so the menu, its shortcut and any
/// button share one handler; the root view registers a handler only while
/// the command applies, which is also what enables its menu item.
mod cmd {
    gpui::actions!(
        rustbird,
        [
            About,
            OpenSettings,
            Quit,
            HideApp,
            HideOthers,
            ShowAll,
            NewMessage,
            ImportMailboxes,
            ExportMailbox,
            CloseWindow,
            FindInFolder,
            TogglePlainText,
            ToggleHtmlSource,
            ShowMail,
            ShowCalendar,
            GetNewMail,
            MarkAllRead,
            ApplyRules,
            NewFolder,
            DeleteFolder,
            Reply,
            ReplyAll,
            Forward,
            Archive,
            MoveToJunk,
            DeleteMessage,
            ToggleFlag,
            ToggleRead,
            Minimize,
            Zoom,
            ShowContacts,
        ]
    );
}

/// Key context of the main view; plain-key bindings (Delete) live here so
/// a focused text field, a deeper context, always wins them.
const MAIN_CONTEXT: &str = "Rustbird";

/// Shortcuts follow Apple Mail. Bindings also label the menu items.
fn bind_command_keys(cx: &mut App) {
    use gpui::KeyBinding;
    let ctx = Some(MAIN_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("cmd-q", cmd::Quit, None),
        KeyBinding::new("cmd-,", cmd::OpenSettings, None),
        KeyBinding::new("cmd-h", cmd::HideApp, None),
        KeyBinding::new("alt-cmd-h", cmd::HideOthers, None),
        KeyBinding::new("cmd-n", cmd::NewMessage, None),
        KeyBinding::new("cmd-w", cmd::CloseWindow, None),
        KeyBinding::new("cmd-f", cmd::FindInFolder, None),
        KeyBinding::new("alt-cmd-u", cmd::ToggleHtmlSource, None),
        KeyBinding::new("cmd-1", cmd::ShowMail, None),
        KeyBinding::new("cmd-2", cmd::ShowCalendar, None),
        KeyBinding::new("shift-cmd-n", cmd::GetNewMail, None),
        KeyBinding::new("alt-cmd-l", cmd::ApplyRules, None),
        KeyBinding::new("cmd-r", cmd::Reply, None),
        KeyBinding::new("shift-cmd-r", cmd::ReplyAll, None),
        KeyBinding::new("shift-cmd-f", cmd::Forward, None),
        KeyBinding::new("ctrl-cmd-a", cmd::Archive, None),
        KeyBinding::new("shift-cmd-j", cmd::MoveToJunk, None),
        KeyBinding::new("backspace", cmd::DeleteMessage, ctx),
        KeyBinding::new("delete", cmd::DeleteMessage, ctx),
        KeyBinding::new("shift-cmd-l", cmd::ToggleFlag, None),
        KeyBinding::new("shift-cmd-u", cmd::ToggleRead, None),
        KeyBinding::new("cmd-m", cmd::Minimize, None),
        KeyBinding::new("alt-cmd-c", cmd::ShowContacts, None),
    ]);
    cx.on_action(|_: &cmd::Quit, cx| cx.quit());
    cx.on_action(|_: &cmd::HideApp, cx| cx.hide());
    cx.on_action(|_: &cmd::HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &cmd::ShowAll, cx| cx.unhide_other_apps());
}

/// Menu-bar state that changes item labels or check marks.
#[derive(Clone, Copy, PartialEq)]
struct MenuState {
    view: AppView,
    plain_text: bool,
    html_source: bool,
}

/// The macOS menu bar, laid out like Apple Mail's. Rarely used commands
/// (import, export, rules, folders) live here instead of on screen.
fn app_menus(st: MenuState) -> Vec<gpui::Menu> {
    use gpui::{Menu, MenuItem, OsAction, SystemMenuType};
    use gpui_kit::component::input as edit;
    vec![
        Menu::new("Rustbird").items([
            MenuItem::action("About Rustbird", cmd::About),
            MenuItem::separator(),
            MenuItem::action("Settings…", cmd::OpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide Rustbird", cmd::HideApp),
            MenuItem::action("Hide Others", cmd::HideOthers),
            MenuItem::action("Show All", cmd::ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Rustbird", cmd::Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("New Message", cmd::NewMessage),
            MenuItem::separator(),
            MenuItem::action("Import Mailboxes…", cmd::ImportMailboxes),
            MenuItem::action("Export Mailbox…", cmd::ExportMailbox),
            MenuItem::separator(),
            MenuItem::action("Close Window", cmd::CloseWindow),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", edit::Undo, OsAction::Undo),
            MenuItem::os_action("Redo", edit::Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", edit::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", edit::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", edit::Paste, OsAction::Paste),
            MenuItem::os_action("Select All", edit::SelectAll, OsAction::SelectAll),
            MenuItem::separator(),
            MenuItem::action("Find…", cmd::FindInFolder),
        ]),
        Menu::new("View").items([
            MenuItem::action("Mail", cmd::ShowMail).checked(st.view == AppView::Mail),
            MenuItem::action("Calendar", cmd::ShowCalendar).checked(st.view == AppView::Calendar),
            MenuItem::separator(),
            MenuItem::action("Plain Text Only", cmd::TogglePlainText).checked(st.plain_text),
            MenuItem::action("HTML Source", cmd::ToggleHtmlSource).checked(st.html_source),
        ]),
        Menu::new("Mailbox").items([
            MenuItem::action("Get New Mail", cmd::GetNewMail),
            MenuItem::separator(),
            MenuItem::action("Mark All as Read", cmd::MarkAllRead),
            MenuItem::action("Apply Rules", cmd::ApplyRules),
            MenuItem::separator(),
            MenuItem::action("New Folder…", cmd::NewFolder),
            MenuItem::action("Delete Folder…", cmd::DeleteFolder),
        ]),
        Menu::new("Message").items([
            MenuItem::action("Reply", cmd::Reply),
            MenuItem::action("Reply All", cmd::ReplyAll),
            MenuItem::action("Forward", cmd::Forward),
            MenuItem::separator(),
            MenuItem::action("Archive", cmd::Archive),
            MenuItem::action("Move to Junk", cmd::MoveToJunk),
            MenuItem::action("Delete", cmd::DeleteMessage),
            MenuItem::separator(),
            MenuItem::action("Flag", cmd::ToggleFlag),
            MenuItem::action("Mark as Read / Unread", cmd::ToggleRead),
        ]),
        Menu::new("Window").items([
            MenuItem::action("Minimize", cmd::Minimize),
            MenuItem::action("Zoom", cmd::Zoom),
            MenuItem::separator(),
            MenuItem::action("Contacts", cmd::ShowContacts),
        ]),
    ]
}

// ------------------------------------------------------------------ layout
/// Fixed pane widths in logical px. One source for the layout and for the
/// text-fit budgets (`ellipsize`/`wrap_line`) that must agree with it. The
/// reading pane takes the surplus.
const RAIL_W: f32 = 68.0;
const FOLDER_PANE_W: f32 = 220.0;
const LIST_PANE_W: f32 = 340.0;
/// Settings sheet size, shared by its General and Accounts tabs so
/// switching tabs doesn't resize the sheet.
const SETTINGS_W: f32 = 720.0;
const SETTINGS_H: f32 = 640.0;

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
    warning: Hsla,
    success: Hsla,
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
        warning: t.warning,
        success: t.success,
        accent: t.primary,
        accent_fg: t.primary_foreground,
        surface: t.background,
        soft: t.muted,
    }
}

fn folder_icon(name: &str) -> KitIcon {
    let n = name.to_ascii_lowercase();
    if n.contains("inbox") {
        KitIcon::Inbox
    } else if n.contains("sent") {
        KitIcon::Send
    } else if n.contains("draft") {
        KitIcon::PenLine
    } else if n.contains("trash") {
        KitIcon::Trash
    } else if n.contains("junk") || n.contains("spam") {
        KitIcon::MailWarning
    } else if n.contains("archive") {
        KitIcon::Archive
    } else if n.contains("outbox") {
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

/// What a message-row context-menu item does.
#[derive(Clone, Debug)]
enum MsgMenuAction {
    Reply(bool),
    Forward,
    /// An `act_selected` op: read, flag, archive, junk, notjunk,
    /// delete, or `move:<folder>`.
    Op(String),
}

/// Row state the context menu is built from (captured at render).
#[derive(Clone, Debug)]
struct MsgMenuCtx {
    id: String,
    folder: String,
    unread: bool,
    flagged: bool,
    in_junk: bool,
    folders: Vec<String>,
    tags: Vec<tags_view::TagMenuItem>,
}

/// One row of the folder pane: a real folder (index into the list) or
/// a group header for a parent path that is not a folder itself (e.g.
/// Gmail's non-selectable `[Gmail]`), so nested folders never look
/// like children of the folder drawn above them.
#[derive(Debug, PartialEq, Eq)]
enum FolderRow {
    Folder(usize),
    Group(String),
}

fn folder_rows(names: &[&str]) -> Vec<FolderRow> {
    let mut out = Vec::with_capacity(names.len());
    let mut shown: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (i, name) in names.iter().enumerate() {
        let segs: Vec<&str> = name.split('/').collect();
        for d in 1..segs.len() {
            let parent = segs[..d].join("/");
            let is_folder = names.iter().any(|n| n.eq_ignore_ascii_case(&parent));
            if !is_folder && shown.insert(parent.to_ascii_lowercase()) {
                out.push(FolderRow::Group(parent));
            }
        }
        shown.insert(name.to_ascii_lowercase());
        out.push(FolderRow::Folder(i));
    }
    out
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
}

/// Background startup load: the selected folder's metas first (its
/// folder stats derive from them, no second directory scan), then the
/// remaining folders' stats and all calendars. Spawned from `main`
/// before platform construction so the scan overlaps AppKit/Metal
/// startup instead of starting only after the first window build.
fn spawn_startup_load(store: Store, profile_dir: PathBuf, folder: String) -> Receiver<StartupData> {
    let (tx, rx) = channel();
    thread::spawn(move || {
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
        });
    });
    rx
}

/// (to, cc, bcc, subject, body, attachment count) of a compose.
type ComposeFingerprint = (String, String, String, String, String, usize);

fn compose_fingerprint(c: &ComposeState) -> ComposeFingerprint {
    (
        c.to.clone(),
        c.cc.clone(),
        c.bcc.clone(),
        c.subject.clone(),
        c.body.clone(),
        c.attachments.len(),
    )
}

#[derive(Clone, Copy, PartialEq)]
enum ComposeAction {
    Send,
    Draft,
    Later,
}

#[derive(Default)]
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
/// (office365 / outlook.com) → Microsoft, anything else → Google.
fn form_oauth_provider(f: &AccountForm) -> OAuthProvider {
    let host = [&f.imap_host, &f.smtp_host, &f.pop3_host]
        .into_iter()
        .map(|h| h.trim())
        .find(|h| !h.is_empty())
        .unwrap_or("");
    // Strip an optional ":port".
    OAuthProvider::for_host(host.rsplit_once(':').map_or(host, |(h, _)| h))
}

fn sec_label(s: Security) -> &'static str {
    match s {
        Security::Plain => "Plain",
        Security::StartTls => "STARTTLS",
        Security::Tls => "SSL/TLS",
    }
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

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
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
        }
    }
}
/// UTC timestamp → local wall-clock seconds (same basis as `today_days`).
/// The zone is resolved once: list rows call this every frame.
fn local_ts(utc: i64) -> i64 {
    static TZ: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    TZ.get_or_init(rustbird_calendar::tz::local_tzid)
        .as_deref()
        .and_then(|z| rustbird_calendar::tz::utc_to_local(z, utc))
        .unwrap_or(utc)
}

/// Message-list date for a UTC timestamp (see `date_friendly_local`).
fn date_friendly(ts: Option<i64>) -> String {
    date_friendly_local(ts.map(local_ts))
}

/// Reading-pane date for a UTC timestamp: "Today at 19:24",
/// "Yesterday at 09:10", "Monday at 14:02" within the week,
/// "16 Dec at 14:02" within the year, "16 Dec 2025 at 14:02" otherwise.
fn date_long(utc: i64) -> String {
    date_long_local(local_ts(utc), today_days())
}

fn date_long_local(t: i64, today: i64) -> String {
    const DAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let day = t.div_euclid(86400);
    let time = format_hm(t);
    if day == today {
        return format!("Today at {time}");
    }
    if day == today - 1 {
        return format!("Yesterday at {time}");
    }
    if day < today && today - day < 7 {
        return format!("{} at {time}", DAYS[weekday_from_days(day)]);
    }
    let (y, m, d) = civil_from_days(day);
    let month = MONTHS[(m.clamp(1, 12) - 1) as usize];
    if y == civil_from_days(today).0 {
        format!("{d} {month} at {time}")
    } else {
        format!("{d} {month} {y} at {time}")
    }
}

/// Local folder for an imported mailbox file, or `None` for files that
/// are not mailboxes (Thunderbird's `.msf` indexes and friends).
/// `Sent` → Sent, `Work.sbd/Projects` → `Work/Projects`, `inbox.mbox` →
/// Inbox; special-folder spellings map to Rustbird's own folders.
fn mailbox_folder_for(path: &Path) -> Option<String> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    if matches!(
        ext.as_deref(),
        Some("msf" | "dat" | "json" | "sqlite" | "html" | "js" | "db")
    ) {
        return None;
    }
    let stem = match ext.as_deref() {
        Some("mbox" | "mbx" | "txt") => path.file_stem()?,
        _ => path.file_name()?,
    }
    .to_string_lossy()
    .to_string();
    let mut parts = vec![stem];
    let mut dir = path.parent();
    while let Some(d) = dir {
        let name = d.file_name()?.to_string_lossy().to_string();
        match name.strip_suffix(".sbd") {
            Some(parent) => parts.push(parent.to_string()),
            None => break,
        }
        dir = d.parent();
    }
    parts.reverse();
    let name = parts.join("/");
    Some(match special_folder(&name).filter(|_| parts.len() == 1) {
        Some(SpecialFolder::Inbox) => FOLDER_INBOX.into(),
        Some(SpecialFolder::Sent) => FOLDER_SENT.into(),
        Some(SpecialFolder::Drafts) => FOLDER_DRAFTS.into(),
        Some(SpecialFolder::Trash) => FOLDER_TRASH.into(),
        Some(SpecialFolder::Archive) => FOLDER_ARCHIVE.into(),
        Some(SpecialFolder::Junk) => FOLDER_JUNK.into(),
        Some(SpecialFolder::Outbox) => FOLDER_OUTBOX.into(),
        None => name,
    })
}

/// Split a raw address-list header on top-level commas (not inside
/// quotes or angle brackets).
fn split_addresses(raw: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut quoted, mut angle, mut start) = (false, false, 0);
    for (i, ch) in raw.char_indices() {
        match ch {
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            ',' if !quoted && !angle => {
                out.push(&raw[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&raw[start..]);
    out.into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

/// Display name of one raw address: `"Maya L" <m@x>` → `Maya L`;
/// `<m@x>` or `m@x` → `m@x`.
fn one_display_name(addr: &str) -> &str {
    let addr = addr.trim();
    match addr.rfind('<') {
        Some(lt) => {
            let name = addr[..lt].trim().trim_matches('"').trim();
            if name.is_empty() {
                addr[lt + 1..].trim_end_matches('>').trim()
            } else {
                name
            }
        }
        None => addr.trim_matches('"'),
    }
}

/// People, not headers: the display names of a raw `From`/`To` value,
/// comma-joined (`GitHub <n@github.com>` → `GitHub`).
fn display_names(raw: &str) -> String {
    split_addresses(raw)
        .into_iter()
        .map(one_display_name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Message-list date for a local wall-clock timestamp: time for today,
/// weekday within the last week, "Dec 3" within the year, ISO otherwise.
fn date_friendly_local(ts: Option<i64>) -> String {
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
    CalNewName,
    NewFolderName,
    CalTitle,
    CalDate,
    CalStart,
    CalEnd,
    CalLocation,
    CalDesc,
    // Message filter editor (see filters_view).
    FilterName,
    FilterFolder,
    FilterValue(u8),
    FilterHeader(u8),
    // Settings › Tags (see tags_view).
    TagName,
}

impl FieldId {
    const SINGLE_LINE: [FieldId; 32] = [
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
        FieldId::NewFolderName,
        FieldId::CalTitle,
        FieldId::CalDate,
        FieldId::AcctSignature,
        FieldId::AcctPasswordKeychain,
        FieldId::AcctPassword,
        FieldId::CalStart,
        FieldId::CalEnd,
        FieldId::CalLocation,
        FieldId::CalDesc,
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
            FieldId::AcctPassword => "password (stored only in the system keychain)",
            FieldId::CalNewName => "New calendar…",
            FieldId::NewFolderName => "Folder name (use / to nest)",
            FieldId::CalTitle => "Add a title",
            FieldId::CalDate => "YYYY-MM-DD",
            FieldId::CalStart | FieldId::CalEnd => "HH:MM",
            FieldId::CalLocation => "Add a location",
            FieldId::CalDesc => "Add a description",
            FieldId::FilterName => "e.g. Mailing lists",
            FieldId::FilterFolder => "Folder, e.g. Lists/Rust",
            FieldId::FilterValue(_) => "value",
            FieldId::FilterHeader(_) => "e.g. List-Id",
            FieldId::TagName => "New tag name",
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

/// Rustbird's brand accent, written into both registered theme configs.
/// Any later reload of a config (a mode switch, a theme-file reload, the
/// UI driver's `appearance` command) re-applies it, instead of dropping a
/// colour patched onto the live theme afterwards. Raw values are allowed
/// here: this is the theme definition, not a call site. Dark mode uses a
/// lighter blue so links in the reading pane keep their contrast.
fn install_brand_theme(cx: &mut App) {
    fn brand(
        cfg: &std::rc::Rc<ThemeConfig>,
        base: &str,
        hover: &str,
        active: &str,
    ) -> std::rc::Rc<ThemeConfig> {
        let mut c = (**cfg).clone();
        let col = &mut c.colors;
        col.primary = Some(base.into());
        col.primary_hover = Some(hover.into());
        col.primary_active = Some(active.into());
        col.primary_foreground = Some("#ffffff".into());
        col.button_primary = Some(base.into());
        col.button_primary_hover = Some(hover.into());
        col.button_primary_active = Some(active.into());
        col.button_primary_foreground = Some("#ffffff".into());
        std::rc::Rc::new(c)
    }
    Theme::update(cx, |theme| {
        theme.light_theme = brand(&theme.light_theme, "#0060df", "#0053c2", "#004bb0");
        theme.dark_theme = brand(&theme.dark_theme, "#2f80ff", "#4a91ff", "#1f6fe8");
    });
}

/// Switch the kit theme to `mode` (its config carries the brand accent,
/// see `install_brand_theme`) and force/clear the native window-chrome
/// appearance to match (`None` = follow the OS, for the System preference).
fn apply_theme_mode(mode: ThemeMode, pref: ThemePref, cx: &mut App) {
    Theme::change(mode, None, cx);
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
    /// Sync all accounts once when the app starts.
    auto_sync_on_startup: bool,
    /// Background sync: check every account for new messages every
    /// N minutes (Thunderbird's per-account biff interval, applied to
    /// all accounts); 0 = off. New mail raises a desktop notification.
    #[serde(default)]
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

impl Default for GuiSettings {
    fn default() -> Self {
        Self {
            mark_read_on_open: true,
            confirm_delete: true,
            auto_sync_on_startup: false,
            sync_interval_minutes: 0,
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

struct RustbirdApp {
    profile_dir: PathBuf,
    store: Store,
    profile: Profile,
    address_book: AddressBook,
    folders: Vec<FolderInfo>,
    selected_folder: String,
    metas: Vec<MessageMeta>,
    selected_id: Option<String>,
    message: Option<Message>,
    search: String,
    status: String,
    compose: Option<ComposeState>,
    show_accounts: bool,
    show_addrbook: bool,
    /// Message Filters dialog (list, or the editor when `filter_editing`).
    show_filters: bool,
    filters: Vec<rustbird_core::filters::FilterRule>,
    filter_form: filters_view::FilterForm,
    filter_editing: bool,
    /// Import result / save error shown above the filter list.
    filter_notice: String,
    show_about: bool,
    show_settings: bool,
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
    /// The running sync is a background push of local changes: its
    /// result only reaches the status bar on error or new mail.
    pending_quiet: bool,
    /// A local change (delete, move, flag, read…) awaits a push to the
    /// server; turned into a debounced background sync on next render.
    push_requested: bool,
    /// Debounce generation for [`Self::schedule_push`].
    push_gen: u64,
    /// A push was requested while another sync ran: push again after.
    push_after_pending: bool,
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
    /// Compose contents as first rendered; Escape/close only discards a
    /// compose that still matches it (see `close_compose`).
    compose_baseline: Option<ComposeFingerprint>,
    /// Menu bar as last installed; rebuilt when labels/checks change.
    menu_state: Option<MenuState>,
    /// "New Folder" dialog and its name field.
    show_new_folder: bool,
    new_folder_name: String,
    /// Folder awaiting "Delete Folder" confirmation.
    confirm_delete_folder: Option<String>,
    /// When the last Get Messages finished cleanly (sidebar status).
    last_sync_at: Option<i64>,
    /// Move focus off any input on the next render.
    blur_request: bool,
    list_scroll: gpui::UniformListScrollHandle,
    folder_scroll: ScrollHandle,
    reading_scroll: ScrollHandle,
    overlay_scroll: ScrollHandle,
    cal_scroll: ScrollHandle,
    /// Scroll the week/day time grid to working hours on next render.
    cal_scroll_pending: std::cell::Cell<bool>,
    /// Running MCP HTTP server (Settings → Agent access), if enabled.
    mcp_server: Option<rustbird_mcp::HttpServer>,
    /// Tag definitions (`<profile>/tags.json`, shared with the CLI).
    tag_defs: TagSet,
    /// Settings › Tags add row.
    new_tag_name: String,
    new_tag_color: String,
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
        let store = Store::new(profile_dir.join("Mail"));
        let _ = store.init();
        let profile = Profile::load(&profile_dir);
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
        let tag_defs = TagSet::load(&profile_dir);
        let mut app = RustbirdApp {
            profile_dir,
            store,
            profile,
            address_book,
            folders: Vec::new(),
            selected_folder: FOLDER_INBOX.to_string(),
            metas: Vec::new(),
            selected_id: None,
            message: None,
            search: String::new(),
            status: "Loading…".to_string(),
            compose: None,
            show_accounts: false,
            show_addrbook: false,
            show_filters: false,
            filters: Vec::new(),
            filter_form: filters_view::FilterForm::default(),
            filter_editing: false,
            filter_notice: String::new(),
            show_about: false,
            show_settings: false,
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
            pending_quiet: false,
            push_requested: false,
            push_gen: 0,
            push_after_pending: false,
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
            compose_baseline: None,
            menu_state: None,
            show_new_folder: false,
            new_folder_name: String::new(),
            confirm_delete_folder: None,
            last_sync_at: None,
            blur_request: false,
            folder_scroll: ScrollHandle::new(),
            list_scroll: gpui::UniformListScrollHandle::new(),
            reading_scroll: ScrollHandle::new(),
            overlay_scroll: ScrollHandle::new(),
            cal_scroll: ScrollHandle::new(),
            cal_scroll_pending: std::cell::Cell::new(true),
            mcp_server: None,
            tag_defs,
            new_tag_name: String::new(),
            new_tag_color: String::new(),
        };
        app.new_tag_color = tags_view::unused_color(&app.tag_defs).to_string();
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
        if !self.folders.iter().any(|f| f.name == self.selected_folder) {
            if let Some(f) = self.folders.first() {
                self.selected_folder = f.name.clone();
            }
        }
    }

    fn inbox_unread(&self) -> usize {
        self.folders
            .iter()
            .filter(|f| special_folder(&f.name) == Some(SpecialFolder::Inbox))
            .map(|f| f.unread)
            .sum()
    }

    fn refresh_messages(&mut self) {
        let folder = self.selected_folder.clone();
        // Store listings/searches are already newest-first; no re-sort.
        let metas = if self.search.trim().is_empty() {
            self.store.list_messages(&folder).unwrap_or_default()
        } else {
            let q = SearchQuery::parse(&self.search);
            self.store.search_folder(&folder, &q).unwrap_or_default()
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
        let folder = self.selected_folder.clone();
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
        let folder = self.selected_folder.clone();
        match self.store.read_message(&folder, &id) {
            Ok(mut m) => {
                if mark_seen && m.flags.is_unread() {
                    if self.store.toggle_flags(&folder, &id, Flags::SEEN).is_ok() {
                        m.flags.insert(Flags::SEEN);
                        self.push_requested = true;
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

    /// Select a row for a context-menu action without marking it read
    /// (right-click acts on a message; it does not open it).
    fn select_for_action(&mut self, id: &str) {
        if self.selected_id.as_deref() != Some(id) || self.message.is_none() {
            self.selected_id = Some(id.to_string());
            self.load_selected(false);
        }
    }

    /// Right-click menu for a message row (Thunderbird's thread-pane
    /// context menu): every item selects the row first, then runs the
    /// same action as the reading-pane toolbar.
    /// Right-click menu on a folder row. Each command first selects the
    /// folder, so the list shows what the command acted on.
    fn folder_context_menu(
        menu: gpui_kit::component::menu::PopupMenu,
        app: gpui::WeakEntity<RustbirdApp>,
        folder: String,
        has_unread: bool,
        busy: bool,
    ) -> gpui_kit::component::menu::PopupMenu {
        use gpui_kit::component::menu::PopupMenuItem;
        let item = |label: &str,
                    icon: KitIcon,
                    enabled: bool,
                    f: fn(&mut RustbirdApp, &str, &mut Context<RustbirdApp>)| {
            let app = app.clone();
            let folder = folder.clone();
            PopupMenuItem::new(label.to_string())
                .icon(Icon::new(icon))
                .disabled(!enabled)
                .on_click(move |_ev, _window, cx| {
                    let folder = folder.clone();
                    let _ = app.update(cx, move |app, cx| {
                        app.blur_fields();
                        if app.selected_folder != folder {
                            app.select_folder(&folder);
                        }
                        f(app, &folder, cx);
                        cx.notify();
                    });
                })
        };
        menu.item(item(
            "Mark All as Read",
            KitIcon::MailOpen,
            has_unread,
            |app, _, _| app.mark_all_read(),
        ))
        .item(item("Apply Rules", KitIcon::Funnel, !busy, |app, _, cx| {
            app.run_filters_on_folder(cx)
        }))
        .item(item(
            "Export Mailbox…",
            KitIcon::Download,
            true,
            |app, f, _| app.export_folder(f),
        ))
        .separator()
        .item(item(
            "New Folder…",
            KitIcon::FolderPlus,
            true,
            |app, _, _| app.open_new_folder(),
        ))
        .item(item(
            "Delete Folder…",
            KitIcon::Trash,
            Self::can_delete_folder(&folder),
            |app, f, _| app.request_delete_folder(f),
        ))
    }

    fn message_context_menu(
        menu: gpui_kit::component::menu::PopupMenu,
        window: &mut Window,
        cx: &mut Context<gpui_kit::component::menu::PopupMenu>,
        app: gpui::WeakEntity<RustbirdApp>,
        ctx: MsgMenuCtx,
    ) -> gpui_kit::component::menu::PopupMenu {
        use gpui_kit::component::menu::PopupMenuItem;
        let row_id = ctx.id.clone();
        let tag_app = app.clone();
        let item = move |label: &str, icon: KitIcon, action: MsgMenuAction| {
            let app = app.clone();
            let id = row_id.clone();
            PopupMenuItem::new(label.to_string())
                .icon(Icon::new(icon))
                .on_click(move |_ev, _window, cx| {
                    let action = action.clone();
                    let id = id.clone();
                    let _ = app.update(cx, move |app, cx| {
                        app.blur_fields();
                        app.select_for_action(&id);
                        match action {
                            MsgMenuAction::Reply(all) => app.compose_reply(all),
                            MsgMenuAction::Forward => app.compose_forward(),
                            MsgMenuAction::Op(op) => app.act_selected(&op),
                        }
                        cx.notify();
                    });
                })
        };
        let op = |s: &str| MsgMenuAction::Op(s.to_string());
        let mut menu = menu
            .item(item("Reply", KitIcon::Reply, MsgMenuAction::Reply(false)))
            .item(item(
                "Reply All",
                KitIcon::ReplyAll,
                MsgMenuAction::Reply(true),
            ))
            .item(item("Forward", KitIcon::Forward, MsgMenuAction::Forward))
            .separator()
            .item(if ctx.unread {
                item("Mark as Read", KitIcon::MailOpen, op("read"))
            } else {
                item("Mark as Unread", KitIcon::Mail, op("read"))
            })
            .item(item(
                if ctx.flagged { "Remove Star" } else { "Star" },
                KitIcon::Star,
                op("flag"),
            ))
            .separator();
        let targets: Vec<String> = ctx
            .folders
            .iter()
            .filter(|f| !f.eq_ignore_ascii_case(&ctx.folder))
            .cloned()
            .collect();
        if !targets.is_empty() {
            let item = item.clone();
            menu = menu.submenu("Move To", window, cx, move |mut sub, _w, _cx| {
                for f in &targets {
                    sub = sub.item(item(
                        f,
                        folder_icon(f),
                        MsgMenuAction::Op(format!("move:{}", f)),
                    ));
                }
                sub
            });
        }
        {
            let app = tag_app;
            let tags = ctx.tags.clone();
            let id = ctx.id.clone();
            menu = menu.submenu("Tag", window, cx, move |sub, _w, _cx| {
                RustbirdApp::fill_tag_menu(sub, app.clone(), tags.clone(), Some(id.clone()))
            });
        }
        menu.item(item("Archive", KitIcon::Archive, op("archive")))
            .item(if ctx.in_junk {
                item("Mark Not Junk", KitIcon::MailWarning, op("notjunk"))
            } else {
                item("Mark as Junk", KitIcon::MailWarning, op("junk"))
            })
            .separator()
            .item(item("Delete", KitIcon::Trash, op("delete")).danger())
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
        if op.starts_with("tag:") || op == "untag-all" {
            self.apply_tag_op(&id, op);
            return;
        }
        let folder = self.selected_folder.clone();
        let mut training: Option<(u32, u32)> = None;
        let result = match op {
            "delete" => self.store.delete_message(&folder, &id),
            "archive" => {
                if !self.store.folder_exists(FOLDER_ARCHIVE) {
                    let _ = self.store.create_folder(FOLDER_ARCHIVE);
                }
                self.store.move_message(&folder, &id, FOLDER_ARCHIVE)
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
            "read" => self
                .store
                .toggle_flags(&folder, &id, Flags::SEEN)
                .map(|_| ()),
            op if op.starts_with("move:") => {
                let dest = &op["move:".len()..];
                if dest.eq_ignore_ascii_case(&folder) {
                    Ok(())
                } else {
                    self.store.move_message(&folder, &id, dest)
                }
            }
            _ => Ok(()),
        };
        match result {
            Ok(()) => {
                self.push_requested = true;
                let suffix = training
                    .map(|(ham, spam)| format!(" (training: {} ham / {} spam)", ham, spam))
                    .unwrap_or_default();
                let what = match op {
                    "read" => {
                        let unread_now = self
                            .metas
                            .iter()
                            .find(|m| m.id == id)
                            .is_some_and(|m| !m.is_unread());
                        if unread_now {
                            "Marked as unread"
                        } else {
                            "Marked as read"
                        }
                        .to_string()
                    }
                    "flag" => "Star toggled".to_string(),
                    op if op.starts_with("move:") => format!("Moved to {}", &op["move:".len()..]),
                    op => format!("{}: message {}", op, &id[..id.len().min(12)]),
                };
                self.set_status(format!("{}{}", what, suffix));
                if op == "flag" || op == "read" {
                    let mask = if op == "flag" {
                        Flags::FLAGGED
                    } else {
                        Flags::SEEN
                    };
                    if let Some(m) = self.message.as_mut().filter(|m| m.id == id) {
                        m.flags.toggle(mask);
                    }
                    for meta in self.metas.iter_mut() {
                        if meta.id == id {
                            meta.flags.toggle(mask);
                        }
                    }
                    if op == "read" {
                        self.refresh_folders();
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
            let folder_ok = data.folder == self.selected_folder && self.search.trim().is_empty();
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
            } else if !self.folders.iter().any(|f| f.name == self.selected_folder) {
                if let Some(f) = self.folders.first() {
                    self.selected_folder = f.name.clone();
                }
                self.refresh_messages();
            }
            if self.status == "Loading…" {
                self.set_status("Ready");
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
            if folder == self.selected_folder && self.selected_id.as_deref() == Some(id.as_str()) {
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
                let was_sync = self.pending_label == "Get Messages…";
                self.pending_label.clear();
                let quiet = std::mem::take(&mut self.pending_quiet);
                if self.push_after_pending {
                    self.push_after_pending = false;
                    self.push_requested = true;
                }
                if let Some(rest) = res.text.strip_prefix("OK:") {
                    if was_sync {
                        self.last_sync_at = Some(now_ts());
                    }
                    if !quiet || !res.new_mail.is_empty() {
                        self.set_status(rest.trim().to_string());
                    }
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
                    } else {
                        // A sync failing on a later account has already
                        // stored (and filtered) the earlier accounts' mail.
                        self.refresh_folders();
                        self.refresh_messages();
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
                self.pending_quiet = false;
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
        self.start_sync_inner(cx, notify, false);
    }

    /// Push local changes (journaled moves/deletes, flag changes) to
    /// the server soon after they are made, like Thunderbird's online
    /// IMAP operations: debounced 2 s so a burst of deletes or reads
    /// goes up in one quiet background sync. No-op without IMAP.
    fn schedule_push(&mut self, cx: &mut Context<Self>) {
        if !self.profile.accounts.iter().any(|a| a.imap.is_some()) {
            return;
        }
        self.push_gen += 1;
        let gen = self.push_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |app, cx| {
                if app.push_gen != gen {
                    return;
                }
                if app.pending.is_some() {
                    app.push_after_pending = true;
                } else {
                    app.start_sync_inner(cx, false, true);
                }
            });
        })
        .detach();
    }

    fn start_sync_inner(&mut self, cx: &mut Context<Self>, notify: bool, quiet: bool) {
        if self.pending.is_some() {
            return;
        }
        if quiet && self.profile.accounts.is_empty() {
            return;
        }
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
            let text = sync_status_text(result.map(|_| ()).map_err(|e| e.to_string()), &parts);
            let _ = tx.send(PendingResult {
                text,
                new_mail,
                notify,
            });
        });
        self.pending = Some(rx);
        self.pending_quiet = quiet;
        self.pending_label = "Get Messages…".to_string();
        if !quiet {
            self.set_status("Syncing…");
        }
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
            ComposeAction::Later => match rustbird_app::send::queue_outbox(&self.store, &raw) {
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

    /// File › Import Mailboxes…: pick one or more mbox files (or a
    /// Thunderbird profile's extension-less mailbox files) and import
    /// each into the folder its name implies: `Sent` → Sent,
    /// `Work.sbd/Projects` → Work/Projects. Starts in Thunderbird's
    /// profile directory when there is one.
    fn import_mailboxes(&mut self) {
        let mut dialog = rfd::FileDialog::new().set_title("Import Mailboxes");
        if let Some(tb) = thunderbird_profiles_dir().filter(|d| d.is_dir()) {
            dialog = dialog.set_directory(tb);
        }
        let Some(paths) = dialog.pick_files() else {
            return;
        };
        let (mut messages, mut folders, mut failed) = (0usize, Vec::new(), Vec::new());
        for path in paths {
            let Some(folder) = mailbox_folder_for(&path) else {
                continue;
            };
            match std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|b| {
                    self.store
                        .import_mbox(&folder, &b)
                        .map_err(|e| e.to_string())
                }) {
                Ok(n) => {
                    messages += n;
                    if !folders.contains(&folder) {
                        folders.push(folder);
                    }
                }
                Err(e) => failed.push(format!("{folder}: {e}")),
            }
        }
        let mut status = match folders.as_slice() {
            [] => "Nothing imported".to_string(),
            [one] => format!("Imported {messages} messages into {one}"),
            many => format!("Imported {messages} messages into {} folders", many.len()),
        };
        if !failed.is_empty() {
            status = format!("{status}. Couldn’t import {}", failed.join("; "));
        }
        self.set_status(status);
        self.refresh_folders();
        if let Some(first) = folders.first().cloned() {
            self.select_folder(&first);
        }
    }

    /// File › Export Mailbox… for `folder` (the selected one from the
    /// menu, the right-clicked one from a folder's context menu).
    fn export_folder(&mut self, folder: &str) {
        let folder = folder.to_string();
        if let Some(path) = rfd::FileDialog::new()
            .set_file_name(format!("{}.mbox", folder.replace('/', "-")))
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

    fn folder_unread(&self, folder: &str) -> usize {
        self.folders
            .iter()
            .find(|f| f.name == folder)
            .map_or(0, |f| f.unread)
    }

    /// Mailbox › Mark All as Read for the selected folder. Flags change
    /// locally and reach the server through the normal flag push.
    fn mark_all_read(&mut self) {
        let folder = self.selected_folder.clone();
        let unread: Vec<String> = self
            .store
            .list_messages(&folder)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.is_unread())
            .map(|m| m.id)
            .collect();
        let mut done = 0usize;
        for id in &unread {
            if self.store.toggle_flags(&folder, id, Flags::SEEN).is_ok() {
                done += 1;
            }
        }
        for m in self.metas.iter_mut().filter(|m| m.is_unread()) {
            m.flags.insert(Flags::SEEN);
        }
        if let Some(m) = self.message.as_mut() {
            m.flags.insert(Flags::SEEN);
        }
        self.push_requested = true;
        self.refresh_folders();
        self.set_status(format!(
            "Marked {done} message{} in {folder} as read",
            if done == 1 { "" } else { "s" }
        ));
    }

    /// Special folders hold app state (Inbox, Sent, Drafts…), so they
    /// can't be deleted from the UI.
    fn can_delete_folder(name: &str) -> bool {
        special_folder(name).is_none()
    }

    fn open_new_folder(&mut self) {
        self.new_folder_name.clear();
        self.show_new_folder = true;
        self.focus_request = Some(FieldId::NewFolderName);
    }

    fn create_folder_from_dialog(&mut self) {
        let name = self.new_folder_name.trim().trim_matches('/').to_string();
        if name.is_empty() {
            return;
        }
        if self.store.folder_exists(&name) {
            self.set_status(format!("A folder named {name} already exists"));
            return;
        }
        match self.store.create_folder(&name) {
            Ok(()) => {
                // Journaled so the next sync creates it on the server too.
                self.store.record_folder_create(&name);
                self.push_requested = true;
                self.show_new_folder = false;
                self.blur_fields();
                self.refresh_folders();
                self.select_folder(&name);
                self.set_status(format!("Created {name}"));
            }
            Err(e) => self.set_status(format!("Couldn’t create {name}: {e}")),
        }
    }

    fn request_delete_folder(&mut self, name: &str) {
        if Self::can_delete_folder(name) {
            self.confirm_delete_folder = Some(name.to_string());
        }
    }

    fn delete_folder_confirmed(&mut self) {
        let Some(name) = self.confirm_delete_folder.take() else {
            return;
        };
        match self.store.delete_folder(&name) {
            Ok(()) => {
                self.push_requested = true;
                if self.selected_folder == name
                    || self.selected_folder.starts_with(&format!("{name}/"))
                {
                    self.select_folder(FOLDER_INBOX);
                }
                self.refresh_folders();
                self.set_status(format!("Deleted {name}"));
            }
            Err(e) => self.set_status(format!("Couldn’t delete {name}: {e}")),
        }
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
            // Provider follows the servers (Microsoft-hosted → Microsoft).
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
        let id = email.split('@').next().unwrap_or("account").to_string();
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
        };
        let id = self.profile.upsert_account(acc);
        match self.profile.save(&self.profile_dir) {
            Ok(()) => {
                self.account_form.error.clear();
                self.set_status(format!("Account {} saved", id));
            }
            Err(e) => self.account_form.error = format!("Save failed: {}", e),
        }
    }

    fn start_oauth_signin(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let f = &self.account_form;
        // Provider from the server hosts (Microsoft-hosted → Microsoft,
        // else Google). Blank fields fall back to the provider defaults:
        // client ID from GOOGLE_/MICROSOFT_OAUTH_CLIENT_ID env / .env (or
        // a built-in Microsoft ID); secret env GOOGLE_OAUTH_SECRET for
        // Google, none for Microsoft (public client).
        let provider = form_oauth_provider(f);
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
        let email = f.email.trim().to_string();
        let user_or_email = |u: &str| {
            if u.trim().is_empty() {
                email.clone()
            } else {
                u.trim().to_string()
            }
        };
        let hint = email.clone();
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
                        Ok(done) => format!("OK: {} sign-in complete ({})", name, done.join(", ")),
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
        self.pending_label = format!("{} sign-in…", provider.label());
        self.set_status("Waiting for browser sign-in (complete it in your browser)…");
        self.start_poll(cx);
    }

    /// One-click account: browser sign-in, then auto-create the account
    /// (email from the ID token, provider hosts; Gmail excludes
    /// \[Gmail\]/All Mail). Uses the client-ID field, else the provider
    /// default (GOOGLE_/MICROSOFT_OAUTH_CLIENT_ID env/.env, or a built-in
    /// Microsoft ID).
    fn start_oauth_oneclick(&mut self, provider: OAuthProvider, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let f = &self.account_form;
        // The OAuth fields belong to whatever provider the form's servers
        // point at; only reuse them for that same provider.
        let use_fields = form_oauth_provider(f) == provider;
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
                    "OK: {} account {} added — press Get Messages to sync",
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
        self.pending_label = format!("{} sign-in…", kind);
        self.set_status("Waiting for browser sign-in (complete it in your browser)…");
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
            FieldId::CalNewName => &self.cal_new_name,
            FieldId::NewFolderName => &self.new_folder_name,
            FieldId::CalTitle => &self.cal_form.title,
            FieldId::CalDate => &self.cal_form.date,
            FieldId::CalStart => &self.cal_form.start_time,
            FieldId::CalEnd => &self.cal_form.end_time,
            FieldId::CalLocation => &self.cal_form.location,
            FieldId::CalDesc => &self.cal_form.description,
            FieldId::FilterName
            | FieldId::FilterFolder
            | FieldId::FilterValue(_)
            | FieldId::FilterHeader(_) => self.filter_field_text(f),
            FieldId::TagName => &self.new_tag_name,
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
            FieldId::CalNewName => &mut self.cal_new_name,
            FieldId::NewFolderName => &mut self.new_folder_name,
            FieldId::CalTitle => &mut self.cal_form.title,
            FieldId::CalDate => &mut self.cal_form.date,
            FieldId::CalStart => &mut self.cal_form.start_time,
            FieldId::CalEnd => &mut self.cal_form.end_time,
            FieldId::CalLocation => &mut self.cal_form.location,
            FieldId::CalDesc => &mut self.cal_form.description,
            FieldId::FilterName
            | FieldId::FilterFolder
            | FieldId::FilterValue(_)
            | FieldId::FilterHeader(_) => self.filter_field_text_mut(f),
            FieldId::TagName => &mut self.new_tag_name,
        }
    }

    /// Close compose without losing work: an untouched compose just
    /// closes; an edited one is saved to Drafts. If it cannot be saved
    /// (no recipient yet) it stays open and says how to proceed, so a
    /// stray Escape never throws away a written message. `Discard` is the
    /// explicit way to drop it.
    fn close_compose(&mut self, cx: &mut Context<Self>) {
        let Some(c) = self.compose.as_ref() else {
            return;
        };
        let edited = self
            .compose_baseline
            .as_ref()
            .is_some_and(|b| *b != compose_fingerprint(c));
        if !edited {
            self.compose = None;
            self.blur_fields();
            return;
        }
        self.compose_action(ComposeAction::Draft, cx);
        if let Some(c) = &mut self.compose {
            c.error =
                "Add a recipient to save this message as a draft, or choose Discard to delete it."
                    .to_string();
        } else {
            self.blur_fields();
        }
    }

    fn close_top_overlay(&mut self) {
        if self.compose.is_some() {
            self.compose = None;
            self.set_status("Compose discarded");
        } else if self.confirm_delete {
            self.confirm_delete = false;
        } else if self.confirm_delete_folder.is_some() {
            self.confirm_delete_folder = None;
        } else if self.show_new_folder {
            self.show_new_folder = false;
        } else if self.show_accounts {
            self.show_accounts = false;
        } else if self.show_addrbook {
            self.show_addrbook = false;
        } else if self.show_filters {
            // Esc in the editor goes back to the list.
            if self.filter_editing {
                self.filter_editing = false;
            } else {
                self.show_filters = false;
            }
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
            if self.compose.is_some() {
                self.close_compose(cx);
            } else {
                self.close_top_overlay();
            }
            cx.notify();
            return;
        }
        let overlay_open = self.overlay_open();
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
        let plain = !(ks.modifiers.platform || ks.modifiers.control || ks.modifiers.alt);
        if overlay_open || !plain {
            return;
        }
        match self.view {
            AppView::Mail => match ks.key.as_str() {
                "down" | "up" if !ks.modifiers.shift => {
                    self.select_adjacent(if ks.key == "down" { 1 } else { -1 });
                    cx.notify();
                }
                // Thunderbird tag keys: 1–9 toggle a tag, 0 removes all.
                k if k.len() == 1 && k.as_bytes()[0].is_ascii_digit() && !ks.modifiers.shift => {
                    self.tag_shortcut(k.as_bytes()[0] - b'0');
                    cx.notify();
                }
                _ => {}
            },
            AppView::Calendar => {
                if self.cal_handle_key(ks.key.as_str()) {
                    cx.notify();
                }
            }
        }
    }

    /// Move the selection `delta` rows through the visible list and keep
    /// it in view. With nothing selected, Down/Up start at the top.
    fn select_adjacent(&mut self, delta: isize) {
        if self.metas.is_empty() {
            return;
        }
        let current = self
            .selected_id
            .as_deref()
            .and_then(|id| self.metas.iter().position(|m| m.id == id));
        let next = match current {
            Some(i) => (i as isize + delta).clamp(0, self.metas.len() as isize - 1) as usize,
            None => 0,
        };
        if current == Some(next) {
            return;
        }
        let id = self.metas[next].id.clone();
        self.select_message(&id);
        self.list_scroll
            .scroll_to_item(next, gpui::ScrollStrategy::Nearest);
    }

    fn overlay_open(&self) -> bool {
        self.compose.is_some()
            || self.confirm_delete
            || self.show_accounts
            || self.show_addrbook
            || self.show_filters
            || self.show_settings
            || self.show_event_editor
            || self.show_about
            || self.show_new_folder
            || self.confirm_delete_folder.is_some()
    }

    /// Install the menu bar when its labels or check marks change.
    fn sync_menus(&mut self, cx: &mut Context<Self>) {
        let st = MenuState {
            view: self.view,
            plain_text: self.settings.body_as_plain_text,
            html_source: self.show_html_source,
        };
        if self.menu_state != Some(st) {
            self.menu_state = Some(st);
            cx.set_menus(app_menus(st));
        }
    }

    /// Handlers for the menu-bar commands. A handler is registered only
    /// while its command applies, which is what enables the menu item and
    /// its shortcut (GPUI validates menu items against the focused
    /// window's registered actions).
    fn register_commands(
        &self,
        root: gpui::Stateful<gpui::Div>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let overlay = self.overlay_open();
        let mail = self.view == AppView::Mail && !overlay;
        let has_msg = mail && self.message.is_some();
        let has_html = has_msg
            && self
                .message
                .as_ref()
                .and_then(|m| m.html_body.as_deref())
                .is_some_and(|h| !h.trim().is_empty());
        let has_account = !self.profile.accounts.is_empty();
        let idle = self.pending.is_none();
        let folder = self.selected_folder.clone();
        let deletable = mail && Self::can_delete_folder(&folder);
        let unread = mail && self.folder_unread(&folder) > 0;
        root.key_context(MAIN_CONTEXT)
            // Always available.
            .on_action(cx.listener(|app, _: &cmd::About, _w, cx| {
                if !app.overlay_open() {
                    app.show_about = true;
                }
                cx.notify();
            }))
            .on_action(cx.listener(|app, _: &cmd::OpenSettings, _w, cx| {
                if app.compose.is_none() {
                    app.close_top_overlay();
                    app.show_accounts = false;
                    app.show_settings = true;
                }
                cx.notify();
            }))
            .on_action(cx.listener(|app, _: &cmd::CloseWindow, window, cx| {
                if app.compose.is_some() {
                    app.close_compose(cx);
                } else if app.overlay_open() {
                    app.close_top_overlay();
                } else {
                    window.remove_window();
                }
                cx.notify();
            }))
            .on_action(cx.listener(|_app, _: &cmd::Minimize, window, _cx| window.minimize_window()))
            .on_action(cx.listener(|_app, _: &cmd::Zoom, window, _cx| window.zoom_window()))
            // Copy from the reading pane via Edit › Copy (inputs handle
            // their own Copy first, being deeper in the focus path).
            .on_action(
                cx.listener(|_app, _: &gpui_kit::component::input::Copy, window, cx| {
                    let text = gpui_base::TextSelection::selected_text(window, cx)
                        .trim()
                        .to_string();
                    if !text.is_empty() {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                    }
                }),
            )
            .when(!overlay, |d| {
                d.on_action(cx.listener(|app, _: &cmd::ShowMail, _w, cx| {
                    app.switch_view(AppView::Mail);
                    cx.notify();
                }))
                .on_action(cx.listener(|app, _: &cmd::ShowCalendar, _w, cx| {
                    app.switch_view(AppView::Calendar);
                    cx.notify();
                }))
                .on_action(cx.listener(|app, _: &cmd::ShowContacts, _w, cx| {
                    app.show_addrbook = true;
                    cx.notify();
                }))
                .on_action(cx.listener(
                    |app, _: &cmd::ImportMailboxes, _w, cx| {
                        app.import_mailboxes();
                        cx.notify();
                    },
                ))
            })
            .when(!overlay && has_account, |d| {
                d.on_action(cx.listener(|app, _: &cmd::NewMessage, _w, cx| {
                    app.compose_new();
                    if app.compose.is_some() {
                        app.focus_request = Some(FieldId::ComposeTo);
                    }
                    cx.notify();
                }))
            })
            .when(!overlay && has_account && idle, |d| {
                d.on_action(cx.listener(|app, _: &cmd::GetNewMail, _w, cx| {
                    app.start_sync(cx, false);
                    cx.notify();
                }))
            })
            // Mailbox commands act on the selected folder.
            .when(mail, |d| {
                d.on_action(cx.listener(|app, _: &cmd::FindInFolder, _w, cx| {
                    app.focus_request = Some(FieldId::Search);
                    cx.notify();
                }))
                .on_action(cx.listener(|app, _: &cmd::ExportMailbox, _w, cx| {
                    let f = app.selected_folder.clone();
                    app.export_folder(&f);
                    cx.notify();
                }))
                .on_action(cx.listener(|app, _: &cmd::NewFolder, _w, cx| {
                    app.open_new_folder();
                    cx.notify();
                }))
                .on_action(cx.listener(
                    |app, _: &cmd::TogglePlainText, _w, cx| {
                        app.settings.body_as_plain_text = !app.settings.body_as_plain_text;
                        app.reading_cache = None;
                        app.save_settings();
                        cx.notify();
                    },
                ))
            })
            .when(mail && idle, |d| {
                d.on_action(cx.listener(|app, _: &cmd::ApplyRules, _w, cx| {
                    app.run_filters_on_folder(cx);
                    cx.notify();
                }))
            })
            .when(unread, |d| {
                d.on_action(cx.listener(|app, _: &cmd::MarkAllRead, _w, cx| {
                    app.mark_all_read();
                    cx.notify();
                }))
            })
            .when(deletable, |d| {
                d.on_action(cx.listener(|app, _: &cmd::DeleteFolder, _w, cx| {
                    let f = app.selected_folder.clone();
                    app.request_delete_folder(&f);
                    cx.notify();
                }))
            })
            .when(has_html, |d| {
                d.on_action(cx.listener(|app, _: &cmd::ToggleHtmlSource, _w, cx| {
                    app.show_html_source = !app.show_html_source;
                    cx.notify();
                }))
            })
            // Message commands act on the selected message.
            .when(has_msg, |d| {
                d.on_action(cx.listener(|app, _: &cmd::Reply, _w, cx| {
                    app.compose_reply(false);
                    cx.notify();
                }))
                .on_action(cx.listener(|app, _: &cmd::ReplyAll, _w, cx| {
                    app.compose_reply(true);
                    cx.notify();
                }))
                .on_action(cx.listener(|app, _: &cmd::Forward, _w, cx| {
                    app.compose_forward();
                    cx.notify();
                }))
                .on_action(cx.listener(|app, _: &cmd::Archive, _w, cx| {
                    app.act_selected("archive");
                    cx.notify();
                }))
                .on_action(cx.listener(|app, _: &cmd::MoveToJunk, _w, cx| {
                    let in_junk = app
                        .message
                        .as_ref()
                        .is_some_and(|m| m.folder.eq_ignore_ascii_case(FOLDER_JUNK));
                    app.act_selected(if in_junk { "notjunk" } else { "junk" });
                    cx.notify();
                }))
                .on_action(cx.listener(|app, _: &cmd::DeleteMessage, _w, cx| {
                    app.act_selected("delete");
                    cx.notify();
                }))
                .on_action(cx.listener(|app, _: &cmd::ToggleFlag, _w, cx| {
                    app.act_selected("flag");
                    cx.notify();
                }))
                .on_action(cx.listener(|app, _: &cmd::ToggleRead, _w, cx| {
                    app.act_selected("read");
                    cx.notify();
                }))
            })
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
        for field in FieldId::SINGLE_LINE
            .into_iter()
            .chain(filters_view::FILTER_INPUTS)
            .chain(tags_view::TAG_INPUTS)
        {
            let value = self.field_text(field).to_string();
            let state = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(field.placeholder())
                    .default_value(value)
            });
            if field == FieldId::AcctPassword {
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
        } else if field == FieldId::NewFolderName {
            self.create_folder_from_dialog();
        } else if field == FieldId::TagName {
            self.add_tag_from_settings();
        } else if self.show_event_editor
            && matches!(
                field,
                FieldId::CalTitle
                    | FieldId::CalDate
                    | FieldId::CalStart
                    | FieldId::CalEnd
                    | FieldId::CalLocation
                    | FieldId::CalDesc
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
        let tag_defs = self.tag_defs.clone();
        let (tx, rx) = channel();
        self.search_rx = Some(rx);
        thread::spawn(move || {
            let q = SearchQuery::parse(&query).resolve_tags(&tag_defs);
            let metas = store.search_folder(&folder, &q).unwrap_or_default();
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
            .disabled(!enabled);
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
        Button::new(id)
            .ghost()
            .icon(Icon::new(icon))
            .tooltip(tooltip.to_string())
            .disabled(!enabled)
            .on_click(cx.listener(move |app, _ev, _window, cx| {
                f(app, cx);
                cx.notify();
            }))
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
    /// Initials avatar. Accepts a bare name or a `Name <addr>` string;
    /// initials always come from the display name, never the `<`.
    fn avatar(&self, name: &str, size_px: f32) -> gpui::AnyElement {
        Avatar::new()
            .name(one_display_name(name).to_string())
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
            AppView::Mail => self.selected_folder.clone(),
            AppView::Calendar => "Calendar".to_string(),
        };
        let account = self
            .profile
            .accounts
            .first()
            .map(|a| a.email.clone())
            .unwrap_or_default();
        TitleBar::new()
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
                    .when(!account.is_empty(), |d| {
                        d.child(div().text_color(p.faint).child("·"))
                            .child(div().text_color(p.muted).child(account))
                    }),
            )
            .child(div().w(px(80.0)))
            .into_any_element()
    }

    fn nav_rail(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let unread = self.inbox_unread();
        let item = |id: &'static str,
                    icon: KitIcon,
                    label: &'static str,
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
                .gap(px(3.0))
                .w(px(56.0))
                .py(px(4.0))
                .cursor_pointer()
                .on_click(cx.listener(move |app, _ev, _w, cx| {
                    f(app);
                    cx.notify();
                }))
                .child(ic)
                .child(
                    div()
                        .text_size(px(10.0))
                        .font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if active { p.fg } else { p.muted })
                        .child(label),
                )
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
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .w(px(RAIL_W))
            .flex_none()
            .h_full()
            .py(px(12.0))
            .bg(p.sidebar)
            .border_r_1()
            .border_color(p.border)
            .child(
                div()
                    .pb(px(8.0))
                    .child(app_icon("app-icon-rail", 34.0, 9.0)),
            )
            .child(mail)
            .child(cal)
            .child(div().flex_1())
            .child(contacts)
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

    /// Toolbar band split on the list/reading-pane boundary: the folder
    /// search sits over the list it filters, and the selected message's
    /// commands sit over the message they act on (Apple Mail layout).
    fn toolbar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let busy = self.pending.is_some();
        let has_account = !self.profile.accounts.is_empty();
        let get = Button::new("tb-get")
            .ghost()
            .icon(Icon::new(KitIcon::RefreshCw))
            .loading(busy)
            .tooltip(if busy {
                "Syncing…"
            } else {
                "Get Messages (⇧⌘N)"
            })
            .disabled(busy || !has_account)
            .on_click(cx.listener(|app, _ev, _w, cx| {
                app.start_sync(cx, false);
                cx.notify();
            }));
        div()
            .flex()
            .flex_row()
            .h(px(56.0))
            .flex_none()
            .bg(p.surface)
            .border_b_1()
            .border_color(p.border)
            .child(
                div()
                    .w(px(LIST_PANE_W))
                    .flex_none()
                    .h_full()
                    .flex()
                    .items_center()
                    .px_3()
                    .border_r_1()
                    .border_color(p.border)
                    .child(div().w_full().child(self.search_input(
                        FieldId::Search,
                        "search-input",
                        cx,
                    ))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .px_3()
                    .children(self.message_actions(cx))
                    .child(div().flex_1())
                    .child(get),
            )
            .into_any_element()
    }

    /// Commands for the selected message, grouped respond / triage /
    /// state with hairline separators. Disabled with no selection so the
    /// toolbar keeps its shape.
    fn message_actions(&self, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let p = palette(cx);
        let msg = self.message.as_ref();
        let has = msg.is_some();
        let unread = msg.is_some_and(|m| m.is_unread());
        let flagged = msg.is_some_and(|m| m.flags.contains(Flags::FLAGGED));
        let in_junk = msg.is_some_and(|m| m.folder.eq_ignore_ascii_case(FOLDER_JUNK));
        let (junk_tip, junk_op) = if in_junk {
            ("Not Junk (⇧⌘J)", "notjunk")
        } else {
            ("Junk (⇧⌘J)", "junk")
        };
        let sep = || {
            div()
                .w(px(1.0))
                .h_4()
                .mx_1()
                .bg(p.border)
                .into_any_element()
        };
        vec![
            self.icon_button(
                "rp-reply",
                KitIcon::Reply,
                "Reply (⌘R)",
                has,
                cx,
                |app, _| app.compose_reply(false),
            ),
            self.icon_button(
                "rp-reply-all",
                KitIcon::ReplyAll,
                "Reply All (⇧⌘R)",
                has,
                cx,
                |app, _| app.compose_reply(true),
            ),
            self.icon_button(
                "rp-forward",
                KitIcon::Forward,
                "Forward (⇧⌘F)",
                has,
                cx,
                |app, _| app.compose_forward(),
            ),
            sep(),
            self.icon_button(
                "rp-archive",
                KitIcon::Archive,
                "Archive (⌃⌘A)",
                has,
                cx,
                |app, _| app.act_selected("archive"),
            ),
            self.icon_button(
                "rp-junk",
                KitIcon::MailWarning,
                junk_tip,
                has,
                cx,
                move |app, _| app.act_selected(junk_op),
            ),
            self.icon_button(
                "rp-delete",
                KitIcon::Trash,
                "Delete (⌫)",
                has,
                cx,
                |app, _| app.act_selected("delete"),
            ),
            sep(),
            self.icon_button(
                "rp-flag",
                KitIcon::Star,
                if flagged {
                    "Unflag (⇧⌘L)"
                } else {
                    "Flag (⇧⌘L)"
                },
                has,
                cx,
                |app, _| app.act_selected("flag"),
            ),
            self.icon_button(
                "rp-read",
                if unread {
                    KitIcon::MailOpen
                } else {
                    KitIcon::Mail
                },
                if unread {
                    "Mark as Read (⇧⌘U)"
                } else {
                    "Mark as Unread (⇧⌘U)"
                },
                has,
                cx,
                |app, _| app.act_selected("read"),
            ),
            self.tag_menu_button(cx),
        ]
    }

    /// Sidebar footer status: what the user wants to know about sync at a
    /// glance (is it running, how fresh is the mail), not commands.
    fn sync_status_line(&self) -> String {
        if self.pending.is_some() && self.pending_label == "Get Messages…" {
            return "Checking for mail…".to_string();
        }
        match self.last_sync_at {
            Some(t) if now_ts() - t < 60 => "Updated just now".to_string(),
            Some(t) => format!("Updated at {}", format_hm(local_ts(t))),
            None => self
                .profile
                .accounts
                .first()
                .map(|a| a.email.clone())
                .unwrap_or_default(),
        }
    }

    fn folder_pane(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let has_account = !self.profile.accounts.is_empty();
        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        let names: Vec<&str> = self.folders.iter().map(|f| f.name.as_str()).collect();
        for entry in folder_rows(&names) {
            let f = match entry {
                FolderRow::Folder(i) => &self.folders[i],
                FolderRow::Group(path) => {
                    let depth = path.matches('/').count();
                    let label = path.rsplit('/').next().unwrap_or(&path).to_string();
                    rows.push(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .pl(px(10.0 + depth as f32 * 16.0))
                            .pr(px(10.0))
                            .h(px(34.0))
                            .flex_none()
                            .child(
                                Icon::new(KitIcon::Folder)
                                    .size(px(16.0))
                                    .text_color(p.muted),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .text_color(p.muted)
                                    .child(label),
                            )
                            .into_any_element(),
                    );
                    continue;
                }
            };
            let selected = f.name == self.selected_folder;
            let name = f.name.clone();
            let depth = f.name.matches('/').count();
            let leaf_label = f.name.rsplit('/').next().unwrap_or(&f.name).to_string();
            let mut row = div()
                .id(SharedString::from(format!("folder-{}", f.name)))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .rounded_md()
                .pl(px(10.0 + depth as f32 * 16.0))
                .pr(px(10.0))
                .h(px(34.0))
                .flex_none()
                .cursor_pointer()
                .on_click(cx.listener(move |app, _ev, _window, cx| {
                    app.blur_fields();
                    app.select_folder(&name.clone());
                    cx.notify();
                }))
                .child(
                    Icon::new(folder_icon(&f.name))
                        .size(px(16.0))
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
                row.bg(p.accent.opacity(0.12))
            } else {
                row.hover(|s| s.bg(p.hover))
            };
            if f.unread > 0 {
                row = row.child(
                    div()
                        .flex_none()
                        .rounded_full()
                        .px(px(7.0))
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .bg(if selected {
                            p.accent
                        } else {
                            p.accent.opacity(0.14)
                        })
                        .text_color(if selected { p.accent_fg } else { p.accent })
                        .child(f.unread.to_string()),
                );
            }
            let app = cx.weak_entity();
            let menu_folder = f.name.clone();
            let has_unread = f.unread > 0;
            let busy = self.pending.is_some();
            rows.push(
                row.context_menu(move |menu, _window, _cx| {
                    Self::folder_context_menu(
                        menu,
                        app.clone(),
                        menu_folder.clone(),
                        has_unread,
                        busy,
                    )
                })
                .into_any_element(),
            );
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
        let mut col = div()
            .flex()
            .flex_col()
            .w(px(FOLDER_PANE_W))
            .flex_none()
            .h_full()
            .bg(p.sidebar)
            .border_r_1()
            .border_color(p.border)
            .child(
                div()
                    .px(px(12.0))
                    .h(px(56.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        Button::new("fp-compose")
                            .primary()
                            .w_full()
                            .icon(Icon::new(KitIcon::SquarePen))
                            .label("New message")
                            .disabled(!has_account)
                            .on_click(cx.listener(|app, _ev, _w, cx| {
                                app.compose_new();
                                if app.compose.is_some() {
                                    app.focus_request = Some(FieldId::ComposeTo);
                                }
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("folder-scroll")
                    .track_scroll(&self.folder_scroll)
                    .overflow_y_scroll()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .px(px(8.0))
                    .py(px(10.0))
                    .child(
                        div()
                            .px(px(10.0))
                            .pb(px(6.0))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.faint)
                            .child("FOLDERS"),
                    )
                    .children(rows),
            );
        let footer = if let Some(acct) = self.profile.accounts.first() {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(self.avatar(
                    if acct.name.is_empty() {
                        &acct.email
                    } else {
                        &acct.name
                    },
                    30.0,
                ))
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
                                .child(if acct.name.is_empty() {
                                    acct.email.clone()
                                } else {
                                    acct.name.clone()
                                }),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(p.muted)
                                .child(self.sync_status_line()),
                        ),
                )
        } else {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .text_color(p.muted)
                        .child("No account configured."),
                )
                .child(Self::action_button(
                    "add-account-first",
                    KitIcon::Plus,
                    "Add account",
                    BtnStyle::Normal,
                    true,
                    cx,
                    |app, _cx| app.show_accounts = true,
                ))
        };
        col = col.child(
            div()
                .flex_none()
                .px(px(12.0))
                .py(px(10.0))
                .border_t_1()
                .border_color(p.border)
                .child(footer),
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
        // People, not headers: list rows show display names only.
        let person = display_names(m.sender_label());
        let who = if is_sent_like && !m.to.is_empty() {
            format!("To: {}", display_names(&m.to))
        } else {
            person.clone()
        };
        // Text column width: list pane - 16 slot px - 20 row px - 60 fixed
        // (unread dot 8 + avatar 32 + two 10px gaps). Sender budget also
        // reserves the date label; subject budget reserves the marker
        // icons. 0.92 factor covers char_em model error (see wrap_line use
        // in the reading pane).
        let text_px = LIST_PANE_W - 96.0;
        let date_label = date_friendly(m.date.or(m.internal_date));
        let date_px = date_label.chars().map(char_em).sum::<f32>() * 12.0;
        let sender_em = ((text_px - 8.0 - date_px) / 14.0 * 0.92).max(4.0);
        let who_shown = ellipsize(&who, sender_em);
        let marker_icons = u8::from(m.has_attachments) + u8::from(flagged);
        let markers_px = if marker_icons > 0 {
            8.0 + f32::from(marker_icons) * 17.0
        } else {
            0.0
        } + tags_view::tag_dots_px(&m.tags);
        let subject_em = ((text_px - markers_px) / 14.0 * 0.92).max(4.0);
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
        if let Some(dots) = self.tag_dots(&m.id, &m.tags, p.muted) {
            markers = markers.child(dots);
        }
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
                    .text_color(p.warning),
            );
        }
        let mut row = div()
            .id(SharedString::from(format!("msg-{}", m.id)))
            .flex()
            .flex_row()
            .gap(px(10.0))
            .items_start()
            .w_full()
            .px(px(10.0))
            .py(px(10.0))
            .rounded_lg()
            .cursor_pointer()
            .on_click(cx.listener(move |app, _ev, _window, cx| {
                app.blur_fields();
                app.select_message(&id_clone.clone());
                cx.notify();
            }))
            // Unread lane: fixed width so names stay on one spine whether
            // or not the dot shows; centred on the avatar's midline.
            .child(
                div().w(px(8.0)).flex_none().pt(px(12.0)).child(
                    div()
                        .w(px(8.0))
                        .h(px(8.0))
                        .rounded_full()
                        .when(unread, |d| d.bg(p.accent)),
                ),
            )
            .child(self.avatar(&person, 32.0))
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
        let ctx = MsgMenuCtx {
            id: m.id.clone(),
            folder: m.folder.to_string(),
            unread,
            flagged,
            in_junk: m.folder.eq_ignore_ascii_case(FOLDER_JUNK),
            folders: self.folders.iter().map(|f| f.name.clone()).collect(),
            tags: self.tag_menu_items(&m.tags),
        };
        let app = cx.weak_entity();
        // Full-width slot: without it uniform_list sizes each row to its
        // content, and short names pull the date/marker lane inward.
        div()
            .w_full()
            .px(px(8.0))
            .child(row.context_menu(move |menu, window, cx| {
                Self::message_context_menu(menu, window, cx, app.clone(), ctx.clone())
            }))
            .into_any_element()
    }

    fn message_list(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let folder_info = self.folders.iter().find(|f| f.name == self.selected_folder);
        let (total, unread) = folder_info.map(|f| (f.total, f.unread)).unwrap_or((0, 0));
        let mut sub = format!("{} messages", total);
        if unread > 0 {
            sub = format!("{} · {} unread", sub, unread);
        }
        if !self.search.is_empty() {
            sub = format!(
                "{} matching “{}”",
                self.metas.len(),
                truncate(&self.search, 24)
            );
        }
        let header = div()
            .flex()
            .flex_col()
            .justify_center()
            .px(px(18.0))
            .h(px(64.0))
            .flex_none()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child(
                        folder_info
                            .map(|f| f.name.clone())
                            .unwrap_or_else(|| self.selected_folder.clone()),
                    ),
            )
            .child(div().text_xs().text_color(p.muted).child(sub));
        // Import belongs where it's needed: an Inbox that has never had mail.
        // With no account the welcome panel already offers import.
        let empty_inbox = self.search.is_empty()
            && total == 0
            && self.selected_folder == FOLDER_INBOX
            && !self.profile.accounts.is_empty();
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
                        .child(if !self.search.is_empty() {
                            "No matches"
                        } else if empty_inbox {
                            "No mail yet"
                        } else {
                            "This folder is empty"
                        }),
                )
                .child(
                    div()
                        .max_w(px(260.0))
                        .text_center()
                        .text_color(p.muted)
                        .text_xs()
                        .child(if !self.search.is_empty() {
                            "Try a different search."
                        } else if empty_inbox {
                            "New mail appears here. You can also import mailboxes from Thunderbird or an mbox file."
                        } else {
                            ""
                        }),
                )
                .when(empty_inbox, |d| {
                    d.child(div().pt_2().child(Self::action_button(
                        "empty-import",
                        KitIcon::Download,
                        "Import Mailboxes…",
                        BtnStyle::Normal,
                        true,
                        cx,
                        |app, _cx| app.import_mailboxes(),
                    )))
                })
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
            .w(px(LIST_PANE_W))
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
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!("{}{}", when, where_)),
                    )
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
        let Some(inv) = self
            .reading_cache
            .as_ref()
            .and_then(|c| c.invitation.clone())
        else {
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
            let text =
                match rustbird_app::send::send_message(&store, &profile_dir, &account, &c, &raw) {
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
        let Some(inv) = self
            .reading_cache
            .as_ref()
            .and_then(|c| c.invitation.clone())
        else {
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
                );
            // First run: no account yet. Offer the two ways in: set up an
            // account, or bring existing mail over from Thunderbird.
            if self.profile.accounts.is_empty() {
                col = col
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.fg)
                            .child("Welcome to Rustbird"),
                    )
                    .child(
                        div()
                            .max_w(px(360.0))
                            .text_center()
                            .text_sm()
                            .text_color(p.muted)
                            .child("Add an account to send and receive mail, or bring your mail over from Thunderbird."),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .pt_2()
                            .child(Self::action_button(
                                "welcome-add",
                                KitIcon::Plus,
                                "Add Account…",
                                BtnStyle::Primary,
                                true,
                                cx,
                                |app, _cx| app.show_accounts = true,
                            ))
                            .child(Self::action_button(
                                "welcome-import",
                                KitIcon::Download,
                                "Import from Thunderbird…",
                                BtnStyle::Normal,
                                true,
                                cx,
                                |app, _cx| app.import_mailboxes(),
                            )),
                    );
            } else {
                col = col.child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.fg)
                        .child("No message selected"),
                );
            }
            return col.into_any_element();
        };

        // Header identity: the sender's name leads, the address follows
        // muted; recipients are names only (addresses on the sender line
        // are what people check for phishing, not on the "To" line).
        let (from_name, from_email) = match msg.from.first() {
            Some(a) => match a.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                Some(n) => (n.to_string(), a.email.clone()),
                None => (a.email.clone(), String::new()),
            },
            None => ("(unknown sender)".to_string(), String::new()),
        };
        let names = |addrs: &[MailAddress]| {
            addrs
                .iter()
                .map(|a| {
                    a.name
                        .as_deref()
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                        .unwrap_or(&a.email)
                        .to_string()
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut recipients = format!("To: {}", names(&msg.to));
        if !msg.cc.is_empty() {
            recipients = format!("{}  ·  Cc: {}", recipients, names(&msg.cc));
        }
        let when = msg
            .date
            .or(msg.internal_date)
            .map(date_long)
            .unwrap_or_default();

        // Inner reading-pane width in px: viewport minus rail, folder pane,
        // message list and body padding (28*2). The subject
        // is wrapped to this width (see wrap_line); the body is laid out
        // by the rich text view itself.
        let pane_inner_px =
            (window.viewport_size().width.as_f32() - RAIL_W - FOLDER_PANE_W - LIST_PANE_W - 56.0)
                .max(160.0);
        let subject_max_em = pane_inner_px / 20.0 * 0.85;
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
                .with_link(p.accent),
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
        if let Some(banner) = self.remote_images_banner(msg, &p, cx) {
            body_col = body_col.child(banner);
        }
        body_col = body_col.child(div().w_full().min_w_0().child(body_view));
        if !msg.attachments.is_empty() {
            let mut grid = div().flex().flex_row().flex_wrap().gap_2();
            for (att_idx, att) in msg.attachments.iter().enumerate() {
                grid = grid.child(
                    div()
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
                        )),
                );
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
        // View › HTML Source (⌥⌘U) shows the source under the message.
        if msg.html_body.is_some() {
            let show = self.show_html_source;
            let mut wrap = div()
                .flex()
                .flex_col()
                .w_full()
                .min_w_0()
                .gap_2()
                .pt(px(16.0));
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
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.fg)
                            .child(subject_cached),
                    )
                    .children(self.tag_line(&msg.tags, p.fg))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(self.avatar(&from_name, 40.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_baseline()
                                            .gap_2()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .flex_none()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.fg)
                                                    .child(from_name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child(from_email),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(recipients),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .self_start()
                                    .pt_0p5()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(when),
                            ),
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
                p.warning,
                format!("{}  {}", self.pending_label, self.status),
            )
        } else {
            (p.success, self.status.clone())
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
        self.overlay_shell_with_footer(title, width, height, cx, content, None)
    }

    /// `overlay_shell` with an action bar pinned below the scroll area, so
    /// a dialog's commit buttons stay visible however long its body is.
    fn overlay_shell_with_footer(
        &self,
        title: &str,
        width: f32,
        height: f32,
        cx: &mut Context<Self>,
        content: gpui::AnyElement,
        footer: Option<gpui::AnyElement>,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        div()
            .id("overlay-backdrop")
            .absolute()
            .inset_0()
            // Modal: pointer and scroll-wheel events stop here instead of
            // also reaching the mail list or panes behind the dialog.
            .occlude()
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
                                        if app.compose.is_some() {
                                            app.close_compose(cx);
                                        } else {
                                            app.close_top_overlay();
                                        }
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
                    )
                    .when_some(footer, |panel, footer| {
                        panel.child(
                            div()
                                .flex_none()
                                .px_5()
                                .py_3()
                                .border_t_1()
                                .border_color(p.border)
                                .child(footer),
                        )
                    }),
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
                    // Same label lane as `field_row`, so From, To, Cc,
                    // Bcc and Subject share one leading spine.
                    .child(
                        div()
                            .w(px(120.0))
                            .flex_none()
                            .text_sm()
                            .text_color(p.muted)
                            .child("From:"),
                    )
                    .child(from_row),
            )
            .child(self.field_row("To:", FieldId::ComposeTo, "compose-to", cx));
        if state.show_bcc {
            body = body
                .child(self.field_row("Cc:", FieldId::ComposeCc, "compose-cc", cx))
                .child(self.field_row("Bcc:", FieldId::ComposeBcc, "compose-bcc", cx));
        } else {
            // "Bcc" reveals its row from the end of the Cc row (Apple Mail).
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(self.field_row(
                        "Cc:",
                        FieldId::ComposeCc,
                        "compose-cc",
                        cx,
                    )))
                    .child(
                        Button::new("compose-show-bcc")
                            .ghost()
                            .label("Bcc")
                            .tooltip("Add a Bcc field")
                            .on_click(cx.listener(|app, _ev, _w, cx| {
                                if let Some(c) = &mut app.compose {
                                    c.show_bcc = true;
                                }
                                cx.notify();
                            })),
                    ),
            );
        }
        let templates = load_templates(&self.profile_dir);
        if !templates.is_empty() {
            let mut row = div().flex().flex_row().items_center().gap_3().child(
                div()
                    .w(px(120.0))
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
        let footer = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                Button::new("compose-send")
                    .primary()
                    .label(if busy { "Sending…" } else { "Send" })
                    .loading(busy)
                    .disabled(busy)
                    .tooltip("Send (⌘↩)")
                    .on_click(cx.listener(|app, _ev, _w, cx| {
                        app.compose_action(ComposeAction::Send, cx);
                        cx.notify();
                    })),
            )
            .child(self.button(
                "compose-draft",
                "Save Draft",
                BtnStyle::Normal,
                true,
                cx,
                |app, cx| app.compose_action(ComposeAction::Draft, cx),
            ))
            .child(self.button(
                "compose-later",
                "Send Later",
                BtnStyle::Normal,
                true,
                cx,
                |app, cx| app.compose_action(ComposeAction::Later, cx),
            ))
            .child(
                Button::new("compose-attach")
                    .ghost()
                    .icon(Icon::new(KitIcon::Paperclip))
                    .label("Attach…")
                    .on_click(cx.listener(|app, _ev, _w, cx| {
                        if let Some(paths) = rfd::FileDialog::new().pick_files() {
                            if let Some(c) = &mut app.compose {
                                for p in paths {
                                    c.attachments.push(ComposeAttachment::from_path(p));
                                }
                            }
                        }
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(self.button(
                "compose-discard",
                "Discard",
                BtnStyle::Danger,
                true,
                cx,
                |app, _cx| {
                    app.compose = None;
                    app.set_status("Compose discarded");
                },
            ));
        self.overlay_shell_with_footer(
            "New Message",
            760.0,
            680.0,
            cx,
            body.into_any_element(),
            Some(footer.into_any_element()),
        )
    }

    fn accounts_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let mut body = div().flex().flex_col().gap_3().p_5();
        body = body.child(self.settings_tabs(1, cx));
        if self.profile.accounts.is_empty() {
            body = body.child(
                div()
                    .text_sm()
                    .text_color(p.muted)
                    .child("No accounts yet. Add one below."),
            );
        }
        for a in &self.profile.accounts {
            let aid = a.id.clone();
            let srv = |n: &str, c: &Option<ServerConfig>| match c {
                Some(c) => format!("{}: {}:{} ({})", n, c.host, c.port, sec_label(c.security)),
                None => String::new(),
            };
            let mut card = div()
                .flex()
                .flex_col()
                .gap_1()
                .rounded_lg()
                .border_1()
                .border_color(p.border)
                .bg(p.soft)
                .p_3();
            card = card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(self.avatar(if a.name.is_empty() { &a.email } else { &a.name }, 34.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.fg)
                            .child(format!("{} <{}>", a.name, a.email)),
                    )
                    .child(self.button(
                        SharedString::from(format!("acct-remove-{}", a.id)),
                        "Remove",
                        BtnStyle::Danger,
                        true,
                        cx,
                        move |app, _cx| {
                            app.profile.accounts.retain(|x| x.id != aid);
                            let _ = app.profile.save(&app.profile_dir.clone());
                            app.set_status(format!("Removed account {}", aid));
                        },
                    )),
            );
            for line in [
                srv("IMAP", &a.imap),
                srv("POP3", &a.pop3),
                srv("SMTP", &a.smtp),
            ] {
                if !line.is_empty() {
                    card = card.child(div().text_xs().text_color(p.muted).child(line));
                }
            }
            body = body.child(card);
        }

        body = body
            .child(div().h(px(1.0)).bg(p.border).my(px(2.0)))
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child("Add account"),
            )
            .child(self.field_row("Your name:", FieldId::AcctName, "acct-name", cx))
            .child(self.field_row("Email address:", FieldId::AcctEmail, "acct-email", cx))
            .child(self.field_row("IMAP server:", FieldId::ImapHost, "acct-imap-host", cx))
            .child(self.field_row("IMAP user:", FieldId::ImapUser, "acct-imap-user", cx))
            .child(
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
                            .child("IMAP security:"),
                    )
                    .child(self.security_picker(
                        self.account_form.imap_sec,
                        "imap",
                        cx,
                        |app, s| app.account_form.imap_sec = s,
                    )),
            )
            .child(self.field_row("POP3 server:", FieldId::Pop3Host, "acct-pop3-host", cx))
            .child(self.field_row("POP3 user:", FieldId::Pop3User, "acct-pop3-user", cx))
            .child(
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
                            .child("POP3 security:"),
                    )
                    .child(self.security_picker(
                        self.account_form.pop3_sec,
                        "pop3",
                        cx,
                        |app, s| app.account_form.pop3_sec = s,
                    )),
            )
            .child(self.field_row("SMTP server:", FieldId::SmtpHost, "acct-smtp-host", cx))
            .child(self.field_row("SMTP user:", FieldId::SmtpUser, "acct-smtp-user", cx))
            .child(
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
                            .child("SMTP security:"),
                    )
                    .child(self.security_picker(
                        self.account_form.smtp_sec,
                        "smtp",
                        cx,
                        |app, s| app.account_form.smtp_sec = s,
                    )),
            )
            .child(self.field_row("Password env var:", FieldId::PasswordEnv, "acct-pw-env", cx))
            .child(self.field_row(
                "OAuth client ID:",
                FieldId::OauthClientId,
                "acct-oauth-id",
                cx,
            ))
            .child(self.field_row(
                "OAuth secret env:",
                FieldId::OauthSecretEnv,
                "acct-oauth-secret",
                cx,
            ))
            .child(self.field_row(
                "Exclude folders:",
                FieldId::ExcludeFolders,
                "acct-exclude",
                cx,
            ));
        body =
            body.child(self.field_row("Signature:", FieldId::AcctSignature, "acct-signature", cx));
        body = body.child(self.field_row(
            "Password keychain account:",
            FieldId::AcctPasswordKeychain,
            "acct-pw-keychain",
            cx,
        ));
        body = body.child(self.field_row(
            "Password (Keychain):",
            FieldId::AcctPassword,
            "acct-password",
            cx,
        ));
        if !self.account_form.error.is_empty() {
            body = body.child(
                div()
                    .rounded_md()
                    .bg(p.danger_bg)
                    .px(px(12.0))
                    .py(px(8.0))
                    .text_sm()
                    .text_color(p.danger)
                    .child(self.account_form.error.clone()),
            );
        }
        body = body
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .child(self.button("acct-add", "Add / Save account", BtnStyle::Primary, true, cx, |app, _cx| app.add_account_from_form()))
                    .child(self.button("acct-oauth", &format!("Sign in with {} (OAuth)…", form_oauth_provider(&self.account_form).label()), BtnStyle::Normal, self.pending.is_none(), cx, |app, cx| app.start_oauth_signin(cx)))
                    .child(self.button("acct-gmail", "Add Gmail (one click)", BtnStyle::Primary, self.pending.is_none(), cx, |app, cx| app.start_oauth_oneclick(OAuthProvider::Google, cx)))
                    .child(self.button("acct-microsoft", "Add Microsoft 365 / Outlook (one click)", BtnStyle::Primary, self.pending.is_none(), cx, |app, cx| app.start_oauth_oneclick(OAuthProvider::Microsoft, cx))),
            )
            .child(div().text_xs().text_color(p.muted).child("The password itself is read from the named environment variable at sync/send time and is never written to disk."))
            .child(div().text_xs().text_color(p.muted).child("Gmail sign-in needs your own Google OAuth client: set GOOGLE_OAUTH_CLIENT_ID + GOOGLE_OAUTH_SECRET in the env or <profile>/.env (see .env.example), or fill the OAuth fields above. Microsoft sign-in (Microsoft 365, Outlook.com, Hotmail) uses the client ID built into this build, or MICROSOFT_OAUTH_CLIENT_ID; mail only, calendars are not synced. Tokens in <profile>/oauth.json (0600)."));
        self.overlay_shell(
            "Settings",
            SETTINGS_W,
            SETTINGS_H,
            cx,
            body.into_any_element(),
        )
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
            row = row.child(
                self.chip(id, label, current == minutes, cx, move |app, cx| {
                    app.set_sync_interval(minutes, cx)
                }),
            );
        }
        row.into_any_element()
    }

    /// General | Accounts switcher shared by the two Settings panes, so
    /// account setup lives inside Settings instead of its own entry point.
    fn settings_tabs(&self, selected: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        use gpui_kit::component::tab::{Tab, TabBar};
        let app = cx.weak_entity();
        TabBar::new("settings-tabs")
            .segmented()
            .selected_index(selected)
            .child(Tab::new().label("General"))
            .child(Tab::new().label("Accounts"))
            .on_click(move |ix, _window, cx| {
                let ix = *ix;
                let _ = app.update(cx, |app, cx| {
                    app.blur_fields();
                    app.show_settings = ix == 0;
                    app.show_accounts = ix == 1;
                    cx.notify();
                });
            })
            .into_any_element()
    }

    fn settings_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let s = &self.settings;
        let junk_counts = {
            let f = SpamFilter::load(&self.profile_dir);
            (f.ham_msgs, f.spam_msgs)
        };
        let filter_count = {
            let rules = rustbird_core::filters::load_filters(&self.profile_dir);
            (rules.len(), rules.iter().filter(|r| r.enabled).count())
        };
        let mut body = div().flex().flex_col().gap_2().p_5();
        body = body
            .child(div().pb_2().child(self.settings_tabs(0, cx)))
            .child(Self::settings_section(&p, "Appearance"))
            .child(
                div().flex().flex_row().items_center().gap_3().px(px(12.0)).py(px(9.0))
                    .child(div().flex_1().min_w_0().flex().flex_col().gap(px(1.0))
                        .child(div().text_sm().text_color(p.fg).child("Theme"))
                        .child(div().text_xs().text_color(p.muted).child("System follows your OS appearance; Light and Dark always use that mode.")))
                    .child(self.chip("theme-system", "System", s.theme == ThemePref::System, cx, |app, cx| app.set_theme_pref(ThemePref::System, cx)))
                    .child(self.chip("theme-light", "Light", s.theme == ThemePref::Light, cx, |app, cx| app.set_theme_pref(ThemePref::Light, cx)))
                    .child(self.chip("theme-dark", "Dark", s.theme == ThemePref::Dark, cx, |app, cx| app.set_theme_pref(ThemePref::Dark, cx))),
            )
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
            }))
            .child(Self::settings_section(&p, "Message filters"))
            .child(
                div().flex().flex_row().items_center().gap_3().px(px(12.0)).py(px(9.0))
                    .child(div().flex_1().min_w_0().flex().flex_col().gap(px(1.0))
                        .child(div().text_sm().text_color(p.fg).child(match filter_count {
                            (0, _) => "No filters".to_string(),
                            (n, on) => format!("{} filter(s), {} enabled", n, on),
                        }))
                        .child(div().text_xs().text_color(p.muted).child("Sort new Inbox mail automatically: move, tag, mark read, star, junk or delete messages that match your rules.")))
                    .child(self.button("set-filters", "Edit Filters…", BtnStyle::Normal, true, cx, |app, _cx| {
                        app.show_settings = false;
                        app.open_filters();
                    })),
            )
            .child(self.tag_settings(&p, cx))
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
                    .child(self.button("set-junk-reset", "Reset…", BtnStyle::Normal, true, cx, |app, _cx| {
                        let mut filter = SpamFilter::load(&app.profile_dir);
                        filter.reset();
                        let _ = filter.save(&app.profile_dir);
                        app.set_status("Junk training data reset");
                    })),
            )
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
            }))
            .child(div().h(px(1.0)).bg(p.border).my(px(6.0)))
            .child(Self::settings_section(&p, "Profile"))
            .child(
                div().flex().flex_row().items_center().gap_3().px(px(10.0))
                    .child(div().flex_1().min_w_0().truncate().text_sm().text_color(p.muted).child(self.profile_dir.display().to_string()))
                    .child(self.button("set-about", "About Rustbird…", BtnStyle::Quiet, true, cx, |app, _cx| {
                        app.show_settings = false;
                        app.show_about = true;
                    })),
            );
        self.overlay_shell(
            "Settings",
            SETTINGS_W,
            SETTINGS_H,
            cx,
            body.into_any_element(),
        )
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
        // Title names the object; body adds only the consequence.
        let body = div()
            .p_5()
            .text_sm()
            .text_color(p.muted)
            .child("The message moves to Trash.");
        let footer = div()
            .flex()
            .flex_row()
            .justify_end()
            .gap_2()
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
            ));
        self.overlay_shell_with_footer(
            &format!("Delete “{}”?", truncate(&subject, 48)),
            440.0,
            200.0,
            cx,
            body.into_any_element(),
            Some(footer.into_any_element()),
        )
    }

    fn new_folder_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let can_create = !self.new_folder_name.trim().trim_matches('/').is_empty();
        let body = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_5()
            .child(self.text_input(FieldId::NewFolderName, "new-folder-name", false, cx))
            .child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child("The folder is also created on your mail server at the next sync."),
            );
        let footer = div()
            .flex()
            .flex_row()
            .justify_end()
            .gap_2()
            .child(self.button(
                "new-folder-cancel",
                "Cancel",
                BtnStyle::Normal,
                true,
                cx,
                |app, _| {
                    app.show_new_folder = false;
                    app.blur_fields();
                },
            ))
            .child(self.button(
                "new-folder-create",
                "Create",
                BtnStyle::Primary,
                can_create,
                cx,
                |app, _| app.create_folder_from_dialog(),
            ));
        self.overlay_shell_with_footer(
            "New Folder",
            420.0,
            230.0,
            cx,
            body.into_any_element(),
            Some(footer.into_any_element()),
        )
    }

    fn confirm_delete_folder_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let name = self.confirm_delete_folder.clone().unwrap_or_default();
        let count = self
            .folders
            .iter()
            .find(|f| f.name == name)
            .map_or(0, |f| f.total);
        let detail = match count {
            0 => "The folder is removed here and on your mail server. This can’t be undone."
                .to_string(),
            1 => "Its 1 message is deleted here and on your mail server. This can’t be undone."
                .to_string(),
            n => format!(
                "Its {n} messages are deleted here and on your mail server. This can’t be undone."
            ),
        };
        let body = div().p_5().text_sm().text_color(p.muted).child(detail);
        let footer = div()
            .flex()
            .flex_row()
            .justify_end()
            .gap_2()
            .child(self.button(
                "delete-folder-cancel",
                "Cancel",
                BtnStyle::Normal,
                true,
                cx,
                |app, _| app.confirm_delete_folder = None,
            ))
            .child(self.button(
                "delete-folder-yes",
                "Delete",
                BtnStyle::Danger,
                true,
                cx,
                |app, _| app.delete_folder_confirmed(),
            ));
        self.overlay_shell_with_footer(
            &format!("Delete “{name}”?"),
            440.0,
            200.0,
            cx,
            body.into_any_element(),
            Some(footer.into_any_element()),
        )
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
        match &self.compose {
            Some(c) if self.compose_baseline.is_none() => {
                self.compose_baseline = Some(compose_fingerprint(c));
            }
            None => self.compose_baseline = None,
            _ => {}
        }
        if self.push_requested && self.first_frame_rendered {
            self.push_requested = false;
            self.schedule_push(cx);
        }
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
        // Dock icon badge mirrors the unread Inbox count.
        let dock = (self.inbox_unread() > 0).then(|| self.inbox_unread().to_string());
        if dock != self.dock_badge {
            set_dock_badge(dock.as_deref());
            self.dock_badge = dock;
        }
        let p = palette(cx);
        let content = match self.view {
            AppView::Mail => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .child(self.toolbar(cx))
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
        let main = match self.view {
            AppView::Mail => div()
                .flex()
                .flex_row()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .child(self.folder_pane(cx))
                .child(content),
            AppView::Calendar => div().flex().flex_row().flex_1().min_h_0().child(content),
        };
        self.sync_menus(cx);
        let root = self.register_commands(div().id("root"), cx);
        let mut root = root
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
            .child(self.title_bar(cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .child(self.nav_rail(cx))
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
        if self.compose.is_some() {
            root = root.child(self.compose_overlay(cx));
        } else if self.confirm_delete {
            root = root.child(self.confirm_delete_overlay(cx));
        } else if self.confirm_delete_folder.is_some() {
            root = root.child(self.confirm_delete_folder_overlay(cx));
        } else if self.show_new_folder {
            root = root.child(self.new_folder_overlay(cx));
        } else if self.show_accounts {
            root = root.child(self.accounts_overlay(cx));
        } else if self.show_addrbook {
            root = root.child(self.addressbook_overlay(cx));
        } else if self.show_filters {
            root = root.child(self.filters_overlay(cx));
        } else if self.show_settings {
            root = root.child(self.settings_overlay(cx));
        } else if self.show_event_editor {
            root = root.child(self.event_editor_overlay(cx));
        } else if self.show_about {
            root = root.child(self.about_overlay(cx));
        }
        root
    }
}

/// Status-bar text for a finished sync, in the `OK:`/`ERR:` form
/// `poll_pending` expects. `parts` are the per-account event lines
/// already reported; on failure they are kept ahead of the error so
/// the accounts that did sync are not hidden.
fn sync_status_text(result: Result<(), String>, parts: &[String]) -> String {
    match result {
        Err(e) if parts.is_empty() => format!("ERR: {}", e),
        Err(e) => format!("ERR: {} · {}", parts.join(" · "), e),
        Ok(()) if parts.is_empty() => "ERR: no servers configured for any account".to_string(),
        Ok(()) => format!("OK: {}", parts.join(" · ")),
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
            None => unsafe {
                (o.send1)(tile, set_badge, std::ptr::null_mut());
            },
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

/// Where Thunderbird keeps its profiles on this platform.
fn thunderbird_profiles_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Thunderbird").join("Profiles"))
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Thunderbird/Profiles"))
    } else {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".thunderbird"))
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
            // Wayland app_id / X11 WM_CLASS: matches the Linux desktop
            // entry (packaging/linux/org.rustbird.Rustbird.desktop).
            app_id: Some("org.rustbird.Rustbird".into()),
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
    let startup_rx = spawn_startup_load(early_store, profile_dir.clone(), FOLDER_INBOX.to_string());
    let reopen_profile = profile_dir.clone();
    app.on_reopen(move |cx: &mut App| {
        if cx.windows().is_empty() {
            open_main_window(reopen_profile.clone(), cx, None);
            cx.activate(true);
        }
    });
    app.run(|cx: &mut App| {
        gpui_kit::init(cx);
        bind_command_keys(cx);
        install_brand_theme(cx);
        // Load the branded config now so the first frame is already blue;
        // the window's own preference is applied on its first render.
        Theme::change(cx.window_appearance(), None, cx);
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
        assert_eq!(date_friendly_local(Some(0)), "1970-01-01");
        let now = today_days() * 86400 + 13 * 3600 + 5 * 60;
        assert_eq!(date_friendly_local(Some(now)), "13:05");
    }

    #[test]
    fn date_long_formats() {
        let today = 20_804; // Thu 17 Dec 2026
        let at = |day: i64| day * 86400 + 19 * 3600 + 24 * 60;
        assert_eq!(date_long_local(at(today), today), "Today at 19:24");
        assert_eq!(date_long_local(at(today - 1), today), "Yesterday at 19:24");
        assert_eq!(date_long_local(at(today - 3), today), "Monday at 19:24");
        assert_eq!(date_long_local(at(today - 30), today), "17 Nov at 19:24");
        assert_eq!(
            date_long_local(at(today - 400), today),
            "12 Nov 2025 at 19:24"
        );
    }

    #[test]
    fn mailbox_folder_mapping() {
        let f = |p: &str| mailbox_folder_for(Path::new(p));
        assert_eq!(f("/tb/Mail/Local Folders/Inbox").as_deref(), Some("Inbox"));
        assert_eq!(
            f("/tb/Mail/Local Folders/Sent Messages").as_deref(),
            Some("Sent")
        );
        assert_eq!(f("/tb/Mail/Local Folders/Inbox.msf"), None);
        assert_eq!(f("/tb/Work.sbd/Projects").as_deref(), Some("Work/Projects"));
        assert_eq!(
            f("/tb/Work.sbd/2026.sbd/Q1").as_deref(),
            Some("Work/2026/Q1")
        );
        assert_eq!(f("/x/receipts.mbox").as_deref(), Some("receipts"));
        assert_eq!(f("/x/inbox.mbox").as_deref(), Some("Inbox"));
        // A nested folder that happens to be called "Sent" stays nested.
        assert_eq!(f("/tb/Work.sbd/Sent").as_deref(), Some("Work/Sent"));
    }

    #[test]
    fn display_names_cases() {
        assert_eq!(
            display_names("Maya Lindqvist <maya@x.studio>"),
            "Maya Lindqvist"
        );
        assert_eq!(
            display_names("\"Keller, Jonas\" <j@x.studio>"),
            "Keller, Jonas"
        );
        assert_eq!(display_names("<n@github.com>"), "n@github.com");
        assert_eq!(display_names("plain@x.com"), "plain@x.com");
        assert_eq!(
            display_names("A <a@x>, \"B, C\" <b@x>, d@x"),
            "A, B, C, d@x"
        );
        assert_eq!(display_names(""), "");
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
        // Background sync defaults off for pre-biff settings files.
        assert_eq!(s.sync_interval_minutes, 0);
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
    fn folder_rows_add_headers_for_missing_parents() {
        use FolderRow::*;
        assert_eq!(
            folder_rows(&[
                "Inbox",
                "JIRA",
                "[Gmail]/Important",
                "[Gmail]/Starred",
                "A",
                "A/B",
                "X/Y/Z"
            ]),
            vec![
                Folder(0),
                Folder(1),
                Group("[Gmail]".into()),
                Folder(2),
                Folder(3),
                Folder(4),
                Folder(5),
                Group("X".into()),
                Group("X/Y".into()),
                Folder(6),
            ]
        );
    }

    #[test]
    fn sync_status_text_has_prefixes() {
        let parts = vec![
            "IMAP sync a: 2 new messages (1 filtered)".to_string(),
            "CalDAV a: 0 calendar change(s) applied".to_string(),
        ];
        assert_eq!(
            sync_status_text(Ok(()), &parts),
            "OK: IMAP sync a: 2 new messages (1 filtered) · CalDAV a: 0 calendar change(s) applied"
        );
        assert_eq!(
            sync_status_text(Err("IMAP b: login failed".into()), &parts[..1]),
            "ERR: IMAP sync a: 2 new messages (1 filtered) · IMAP b: login failed"
        );
        assert_eq!(sync_status_text(Err("x".into()), &[]), "ERR: x");
        assert!(sync_status_text(Ok(()), &[]).starts_with("ERR: no servers"));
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
