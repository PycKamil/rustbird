// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Shared helpers, palette, settings and form types for the design app.

use gpui::{
    div, img, px, rgb, AnyElement, App, Hsla, InteractiveElement, IntoElement, ObjectFit,
    ParentElement, SharedString, Styled, StyledImage, WindowAppearance,
};
use gpui_kit::assets::IconName as KitIcon;
use gpui_kit::component::theme::ThemeMode;
use gpui_kit::component::ActiveTheme;
use rustbird_core::*;
use rustbird_store::Store;
pub use rustbird_store::{EncryptionMode, StorageFormat};
use std::borrow::Cow;
use std::path::Path;

pub const APP_ICON: &[u8] = include_bytes!("../assets/icon-small.png");

/// Post a native desktop notification and optionally play the notification
/// sound. The tag lets the platform coalesce repeated updates.
pub fn show_desktop_notification(cx: &App, tag: &str, title: &str, body: &str, sound: bool) {
    let clip = |s: &str, max: usize| -> String { s.chars().take(max).collect() };
    cx.show_system_notification(gpui::SystemNotification {
        tag: SharedString::from(tag.to_string()),
        title: SharedString::from(clip(title, 120)),
        body: SharedString::from(clip(body, 400)),
        actions: Vec::new(),
    });
    if sound {
        crate::tray::play_notification_sound();
    }
}

pub struct AppAssets;

impl gpui::AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        if path == "icons/icon.png" {
            return Ok(Some(Cow::Borrowed(APP_ICON)));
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

pub fn app_icon(id: &'static str, size_px: f32, radius_px: f32) -> gpui::Stateful<gpui::Img> {
    img("icons/icon.png")
        .id(id)
        .w(px(size_px))
        .h(px(size_px))
        .rounded(px(radius_px))
        .object_fit(ObjectFit::Cover)
}

// ------------------------------------------------------------------ palette
#[derive(Clone, Copy)]
pub struct Palette {
    pub fg: Hsla,
    pub muted: Hsla,
    pub faint: Hsla,
    pub border: Hsla,
    pub sidebar: Hsla,
    pub hover: Hsla,
    pub danger: Hsla,
    pub danger_bg: Hsla,
    pub accent: Hsla,
    pub accent_fg: Hsla,
    pub surface: Hsla,
    pub soft: Hsla,
}

pub fn palette(cx: &App) -> Palette {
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BtnStyle {
    Primary,
    Normal,
    Danger,
    Quiet,
}

// ------------------------------------------------------- all-accounts virtual folders

/// Synthetic account id/prefix for the virtual "All accounts" group.
pub const ALL_ACCOUNTS_ID: &str = "__all_accounts__";
pub const ALL_ACCOUNTS_PREFIX: &str = "__all_accounts__";
/// Virtual custom folders are `__all_accounts__/custom/<real folder name>`.
pub const ALL_ACCOUNTS_CUSTOM_PREFIX: &str = "__all_accounts__/custom/";

/// Special folders merged into the All accounts group, in display order.
pub const ALL_ACCOUNTS_SPECIALS: [&str; 4] =
    [FOLDER_INBOX, FOLDER_SENT, FOLDER_DRAFTS, FOLDER_TRASH];

pub fn is_all_accounts_folder(name: &str) -> bool {
    name.starts_with(ALL_ACCOUNTS_CUSTOM_PREFIX) || {
        if let Some(rest) = name
            .strip_prefix(ALL_ACCOUNTS_PREFIX)
            .and_then(|r| r.strip_prefix('/'))
        {
            !rest.is_empty()
                && !rest.contains('/')
                && !rest.ends_with('/')
                && special_folder(rest).is_some()
                && ALL_ACCOUNTS_SPECIALS
                    .iter()
                    .any(|s| special_folder(s) == special_folder(rest))
        } else {
            false
        }
    }
}

pub fn is_all_accounts_merged_special(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix(ALL_ACCOUNTS_PREFIX)
        .and_then(|r| r.strip_prefix('/'))
    else {
        return false;
    };
    !rest.contains('/')
        && ALL_ACCOUNTS_SPECIALS
            .iter()
            .any(|s| special_folder(s) == special_folder(rest))
}

pub fn all_accounts_special_name(special: SpecialFolder) -> Option<&'static str> {
    ALL_ACCOUNTS_SPECIALS
        .iter()
        .copied()
        .find(|s| special_folder(s) == Some(special))
}

pub fn all_accounts_merged_folder(special: SpecialFolder) -> Option<String> {
    all_accounts_special_name(special).map(|s| format!("{}/{}", ALL_ACCOUNTS_PREFIX, s))
}

/// Canonical local leaf name for a special folder, used when mapping a move
/// target onto each message's own account namespace.
pub fn canonical_special_folder(special: SpecialFolder) -> &'static str {
    match special {
        SpecialFolder::Inbox => FOLDER_INBOX,
        SpecialFolder::Sent => FOLDER_SENT,
        SpecialFolder::Drafts => FOLDER_DRAFTS,
        SpecialFolder::Trash => FOLDER_TRASH,
        SpecialFolder::Archive => FOLDER_ARCHIVE,
        SpecialFolder::Junk => FOLDER_JUNK,
        SpecialFolder::Outbox => FOLDER_OUTBOX,
    }
}

pub fn all_accounts_custom_virtual(actual: &str) -> String {
    format!("{}{}", ALL_ACCOUNTS_CUSTOM_PREFIX, actual)
}

pub fn all_accounts_custom_actual(name: &str) -> Option<&str> {
    name.strip_prefix(ALL_ACCOUNTS_CUSTOM_PREFIX)
}

/// Leaf display name of a (possibly nested / account-namespaced) folder.
pub fn folder_leaf(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

pub fn folder_icon(name: &str) -> KitIcon {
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

// ------------------------------------------------------------------ dates
pub fn today_days() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let local_naive = rustbird_calendar::tz::local_tzid()
        .and_then(|z| rustbird_calendar::tz::utc_to_local(&z, now))
        .unwrap_or(now);
    local_naive.div_euclid(86400)
}

pub fn format_ymd(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{:04}-{:02}-{:02}", y, m, d)
}

pub fn format_day_label(days: i64) -> String {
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

pub fn parse_hm(s: &str) -> Option<i64> {
    let (h, m) = s.trim().split_once(':')?;
    let h: i64 = h.parse().ok()?;
    let m: i64 = m.parse().ok()?;
    if (0..24).contains(&h) && (0..60).contains(&m) {
        Some(h * 3600 + m * 60)
    } else {
        None
    }
}

pub fn format_hm(ts: i64) -> String {
    let tod = ts.rem_euclid(86400);
    format!("{:02}:{:02}", tod / 3600, (tod % 3600) / 60)
}

pub fn date_friendly(ts: Option<i64>) -> String {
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

/// Day/Month/Year without leading zeros, e.g. `5/3/2026`.
pub fn date_dmy(ts: Option<i64>) -> String {
    let Some(t) = ts else { return String::new() };
    let day = t.div_euclid(86400);
    let (y, m, d) = civil_from_days(day);
    format!("{}/{}/{}", d, m, y)
}

pub fn fmt_size(n: u64) -> String {
    if n < 1024 {
        format!("{} B", n)
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    }
}

pub fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

// ------------------------------------------------------------------ fields
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum FieldId {
    Search,
    QuickFilter,
    ComposeFrom,
    ComposeTo,
    ComposeCc,
    ComposeBcc,
    ComposeSubject,
    ComposeBody,
    AddrSearch,
    ContactName,
    ContactEmail,
    ContactPhone,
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
    AcctName,
    AcctEmail,
    AcctSignature,
    ImapHost,
    ImapUser,
    SmtpHost,
    SmtpUser,
    PasswordEnv,
    AcctPassword,
    OauthClientId,
    OauthSecretEnv,
    ExcludeFolders,
    PdfSigText,
    PdfText,
    NewFolder,
    BackupKey,
}

impl FieldId {
    pub const SINGLE_LINE: [FieldId; 36] = [
        FieldId::Search,
        FieldId::QuickFilter,
        FieldId::ComposeFrom,
        FieldId::ComposeTo,
        FieldId::ComposeCc,
        FieldId::ComposeBcc,
        FieldId::ComposeSubject,
        FieldId::AddrSearch,
        FieldId::ContactName,
        FieldId::ContactEmail,
        FieldId::ContactPhone,
        FieldId::CalNewName,
        FieldId::CalTitle,
        FieldId::CalDate,
        FieldId::CalStart,
        FieldId::CalEnd,
        FieldId::CalLocation,
        FieldId::CalDesc,
        FieldId::CalReminder,
        FieldId::TaskTitle,
        FieldId::TaskDue,
        FieldId::AcctName,
        FieldId::AcctEmail,
        FieldId::AcctSignature,
        FieldId::ImapHost,
        FieldId::ImapUser,
        FieldId::SmtpHost,
        FieldId::SmtpUser,
        FieldId::PasswordEnv,
        FieldId::AcctPassword,
        FieldId::OauthClientId,
        FieldId::OauthSecretEnv,
        FieldId::PdfSigText,
        FieldId::PdfText,
        FieldId::NewFolder,
        FieldId::BackupKey,
    ];

    pub fn placeholder(self) -> &'static str {
        match self {
            FieldId::Search => "Search all messages",
            FieldId::QuickFilter => "Filter messages",
            FieldId::ComposeFrom => "Custom sender address, e.g. Name <you@example.com>",
            FieldId::ComposeTo => "name@example.com",
            FieldId::ComposeCc => "name@example.com",
            FieldId::ComposeBcc => "name@example.com",
            FieldId::ComposeBody => "Write your message...",
            FieldId::AddrSearch => "Search contacts",
            FieldId::ContactName => "Name",
            FieldId::ContactEmail => "Email",
            FieldId::ContactPhone => "Phone",
            FieldId::CalNewName => "New calendar...",
            FieldId::CalTitle => "Add a title",
            FieldId::CalDate => "YYYY-MM-DD",
            FieldId::CalStart | FieldId::CalEnd => "HH:MM",
            FieldId::CalLocation => "Add a location",
            FieldId::CalDesc => "Add a description",
            FieldId::CalReminder => "Reminder minutes before (blank = none)",
            FieldId::TaskTitle => "New task...",
            FieldId::TaskDue => "Due YYYY-MM-DD",
            FieldId::AcctName => "Your name",
            FieldId::AcctEmail => "name@example.com",
            FieldId::AcctSignature => "Signature (use \\n for line breaks)",
            FieldId::ImapHost => "imap.example.com:993",
            FieldId::ImapUser => "IMAP username",
            FieldId::SmtpHost => "smtp.example.com:465",
            FieldId::SmtpUser => "SMTP username",
            FieldId::PasswordEnv => "Env var holding the password",
            FieldId::AcctPassword => "App password (saved to encrypted .env)",
            FieldId::OauthClientId => "OAuth client ID (Google or Microsoft)",
            FieldId::OauthSecretEnv => "OAuth secret env (Google; blank for Microsoft)",
            FieldId::ExcludeFolders => "Folders to exclude, comma separated",
            FieldId::PdfSigText => "Type your name",
            FieldId::PdfText => "Add text or date to place on the PDF",
            FieldId::NewFolder => "New folder name",
            FieldId::BackupKey => "Paste backup key",
            _ => "",
        }
    }
}

#[derive(Clone, Default)]
pub struct AccountForm {
    pub email: String,
    pub name: String,
    pub imap_host: String,
    pub imap_user: String,
    pub imap_sec: Security,
    pub smtp_host: String,
    pub smtp_user: String,
    pub smtp_sec: Security,
    pub password_env: String,
    /// New app password typed in the form; written to `<profile>/.env`
    /// under `password_env` and never saved in accounts.json.
    pub password: String,
    pub oauth_client_id: String,
    pub oauth_secret_env: String,
    pub exclude_folders: String,
    pub signature: String,
    pub error: String,
}

#[derive(Clone)]
pub struct CalForm {
    pub title: String,
    pub date: String,
    pub start_time: String,
    pub end_time: String,
    pub location: String,
    pub description: String,
    pub all_day: bool,
    pub freq: String,
    pub error: String,
    pub editing_uid: Option<String>,
    pub calendar_id: String,
    pub orig_calendar: Option<String>,
    pub orig_rrule: Option<String>,
    pub tzid: Option<String>,
    pub reminder: String,
}

impl CalForm {
    pub fn new_for_day(day: i64) -> CalForm {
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

// ------------------------------------------------------------------ theme
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ThemePref {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePref {
    pub fn resolve(self, appearance: WindowAppearance) -> ThemeMode {
        match self {
            ThemePref::System => ThemeMode::from(appearance),
            ThemePref::Light => ThemeMode::Light,
            ThemePref::Dark => ThemeMode::Dark,
        }
    }
}

pub fn apply_theme_mode(mode: ThemeMode, pref: ThemePref, cx: &mut App) {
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

use gpui_kit::component::theme::Theme;

// ------------------------------------------------------------------ settings
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SettingsSection {
    #[default]
    General,
    Appearance,
    Accounts,
    Junk,
    Storage,
    ProfileBackup,
}

impl SettingsSection {
    pub const ALL: [SettingsSection; 6] = [
        SettingsSection::General,
        SettingsSection::Appearance,
        SettingsSection::Accounts,
        SettingsSection::Junk,
        SettingsSection::Storage,
        SettingsSection::ProfileBackup,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SettingsSection::General => "General",
            SettingsSection::Appearance => "Appearance",
            SettingsSection::Accounts => "Accounts",
            SettingsSection::Junk => "Junk Filtering",
            SettingsSection::Storage => "Storage",
            SettingsSection::ProfileBackup => "Backup",
        }
    }

    pub fn icon(self) -> KitIcon {
        match self {
            SettingsSection::General => KitIcon::Settings,
            SettingsSection::Appearance => KitIcon::Image,
            SettingsSection::Accounts => KitIcon::Users,
            SettingsSection::Junk => KitIcon::ShieldCheck,
            SettingsSection::Storage => KitIcon::HardDrive,
            SettingsSection::ProfileBackup => KitIcon::Archive,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub enum AppView {
    #[default]
    Mail,
    AddressBook,
    Calendar,
    Tasks,
    Settings,
}

/// How dates are shown in the message list and reading pane.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub enum DateFormat {
    /// Day/Month/Year without leading zeros (e.g. 5/3/2026).
    #[default]
    Dmy,
    /// Relative: time today, weekday within a week, then month day / ISO year.
    Friendly,
}

/// Where a hovered email link's URL is shown in the status bar.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub enum LinkStatusLocation {
    /// Bottom left, replacing the status text ("Ready").
    #[default]
    Left,
    /// Bottom right, replacing the account and folder counts.
    Right,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct GuiSettings {
    #[serde(default = "default_true")]
    pub mark_read_on_open: bool,
    #[serde(default = "default_true")]
    pub confirm_delete: bool,
    #[serde(default = "default_true")]
    pub auto_sync_on_startup: bool,
    #[serde(default = "default_sync_interval")]
    pub sync_interval_minutes: u32,
    #[serde(default)]
    pub show_html_default: bool,
    #[serde(default)]
    pub body_as_plain_text: bool,
    #[serde(default = "default_true")]
    pub junk_filter_enabled: bool,
    #[serde(default = "default_true")]
    pub idle_watch_enabled: bool,
    /// Minimizing or closing the window keeps Rustbird running in the
    /// notification area instead of quitting.
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    /// Show native desktop notifications for new mail and calendar reminders.
    #[serde(default = "default_true")]
    pub notifications_enabled: bool,
    /// Play a sound alongside desktop notifications.
    #[serde(default = "default_true")]
    pub notification_sound: bool,
    #[serde(default)]
    pub theme: ThemePref,
    #[serde(default)]
    pub(crate) cal_mode: crate::calendar_view::CalMode,
    #[serde(default)]
    pub hidden_calendars: Vec<String>,
    #[serde(default)]
    pub mcp_enabled: bool,
    #[serde(default = "default_mcp_port")]
    pub mcp_port: u16,
    #[serde(default)]
    pub date_format: DateFormat,
    #[serde(default)]
    pub show_size_column: bool,
    /// Show attachments in the detailed footer pane instead of compact chips.
    #[serde(default)]
    pub comprehensive_attachments: bool,
    #[serde(default)]
    pub link_status_location: LinkStatusLocation,
    /// Show the virtual All accounts group first in the folder pane.
    #[serde(default = "default_true")]
    pub show_all_accounts: bool,
    /// On-disk message storage engine.
    #[serde(default)]
    pub storage_format: StorageFormat,
    /// Legacy boolean toggle kept for reading older settings.json files.
    #[serde(default = "default_true")]
    pub storage_encrypt: bool,
    /// Selected at-rest encryption scheme (None / AES-128-GCM / AES-256-GCM);
    /// `None` falls back to the legacy boolean `storage_encrypt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_encryption: Option<EncryptionMode>,
    /// Mail pane and column layout, kept across restarts and view switches.
    #[serde(default = "default_folder_width")]
    pub folder_width: f32,
    #[serde(default = "default_list_width")]
    pub list_width: f32,
    #[serde(default = "default_col_from")]
    pub col_from: f32,
    #[serde(default = "default_col_subject")]
    pub col_subject: f32,
    #[serde(default = "default_col_date")]
    pub col_date: f32,
    #[serde(default = "default_col_size")]
    pub col_size: f32,
    /// Persisted view state: selected account/folder/message, sort,
    /// threading/collapse and scroll offsets.
    #[serde(default)]
    pub selected_account_id: Option<String>,
    #[serde(default = "default_selected_folder")]
    pub selected_folder: String,
    #[serde(default)]
    pub selected_message_id: Option<String>,
    #[serde(default = "default_sort_key")]
    pub sort_key: String,
    #[serde(default)]
    pub sort_asc: bool,
    #[serde(default)]
    pub threaded: bool,
    #[serde(default)]
    pub collapsed_threads: Vec<String>,
    #[serde(default)]
    pub collapsed_accounts: Vec<String>,
    #[serde(default)]
    pub folder_scroll_y: f32,
    #[serde(default)]
    pub list_scroll_y: f32,
    #[serde(default)]
    pub reading_scroll_y: f32,
    #[serde(default)]
    pub cal_scroll_y: f32,
    #[serde(default)]
    pub overlay_scroll_y: f32,
    #[serde(default)]
    pub account_scroll_y: f32,
    #[serde(default)]
    pub window_bounds: Option<[f32; 4]>,
    /// Legacy plaintext warning dismissal / last key rotation metadata shown
    /// in Storage even if the meta file is absent.
    #[serde(default)]
    pub last_key_rotation: Option<String>,
}

fn default_true() -> bool {
    true
}
fn default_folder_width() -> f32 {
    190.0
}
fn default_list_width() -> f32 {
    560.0
}
fn default_col_from() -> f32 {
    130.0
}
fn default_col_subject() -> f32 {
    200.0
}
fn default_col_date() -> f32 {
    76.0
}
fn default_col_size() -> f32 {
    64.0
}

/// Thunderbird's default automatic check interval: every 10 minutes.
fn default_sync_interval() -> u32 {
    10
}

fn default_mcp_port() -> u16 {
    rustbird_mcp::DEFAULT_HTTP_PORT
}
fn default_selected_folder() -> String {
    "Inbox".to_string()
}
fn default_sort_key() -> String {
    "date".to_string()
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
            minimize_to_tray: true,
            notifications_enabled: true,
            notification_sound: true,
            theme: ThemePref::System,
            cal_mode: crate::calendar_view::CalMode::Month,
            hidden_calendars: Vec::new(),
            mcp_enabled: false,
            mcp_port: default_mcp_port(),
            date_format: DateFormat::Dmy,
            show_size_column: false,
            comprehensive_attachments: false,
            link_status_location: LinkStatusLocation::Left,
            show_all_accounts: true,
            storage_format: StorageFormat::ParquetZeroDuck,
            storage_encrypt: true,
            storage_encryption: None,
            folder_width: default_folder_width(),
            list_width: default_list_width(),
            col_from: default_col_from(),
            col_subject: default_col_subject(),
            col_date: default_col_date(),
            col_size: default_col_size(),
            selected_account_id: None,
            selected_folder: default_selected_folder(),
            selected_message_id: None,
            sort_key: default_sort_key(),
            sort_asc: false,
            threaded: false,
            collapsed_threads: Vec::new(),
            collapsed_accounts: Vec::new(),
            folder_scroll_y: 0.0,
            list_scroll_y: 0.0,
            reading_scroll_y: 0.0,
            cal_scroll_y: 0.0,
            overlay_scroll_y: 0.0,
            account_scroll_y: 0.0,
            window_bounds: None,
            last_key_rotation: None,
        }
    }
}

impl GuiSettings {
    /// Effective at-rest encryption scheme, honoring the legacy boolean
    /// toggle for profiles saved before the explicit option existed.
    pub fn encryption_mode(&self) -> EncryptionMode {
        self.storage_encryption.unwrap_or(if self.storage_encrypt {
            EncryptionMode::Aes256Gcm
        } else {
            EncryptionMode::None
        })
    }

    pub fn set_encryption_mode(&mut self, mode: EncryptionMode) {
        self.storage_encryption = Some(mode);
        self.storage_encrypt = mode != EncryptionMode::None;
    }

    pub fn load(profile_dir: &Path) -> Self {
        rustbird_core::secure::read_profile_bytes(profile_dir, &profile_dir.join("settings.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn reset_layout(&mut self) {
        self.folder_width = default_folder_width();
        self.list_width = default_list_width();
        self.col_from = default_col_from();
        self.col_subject = default_col_subject();
        self.col_date = default_col_date();
        self.col_size = default_col_size();
    }

    pub fn reset_columns(&mut self) {
        self.col_from = default_col_from();
        self.col_subject = default_col_subject();
        self.col_date = default_col_date();
        self.col_size = default_col_size();
    }

    pub fn save(&self, profile_dir: &Path) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = rustbird_core::secure::write_profile_bytes(
                profile_dir,
                &profile_dir.join("settings.json"),
                s.as_bytes(),
                true,
            );
        }
    }
}

// ------------------------------------------------------------------ body html
pub const HTML_SOURCE_CAP: usize = 64 * 1024;
pub const INLINE_IMAGES_CAP: usize = 16 * 1024 * 1024;

pub fn build_body_html(
    store: &Store,
    msg: &Message,
    remote: Option<&crate::html_view::InlineImages>,
    plain_text_only: bool,
) -> String {
    let Some(html) = crate::html_view::select_html(msg.html_body.as_deref(), plain_text_only)
    else {
        return crate::html_view::text_to_html(&msg.text_body);
    };
    let mut inline = crate::html_view::InlineImages::new();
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
    crate::html_view::display_html(html, &inline)
}

pub fn is_openable_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    ["http://", "https://", "tel:", "sms:", "webcal://"]
        .iter()
        .any(|p| lower.starts_with(p))
}

pub fn load_profile_env(profile_dir: &Path) {
    rustbird_app::backup::load_profile_env(profile_dir);
}

pub fn settings_section(p: &Palette, title: &str) -> AnyElement {
    div()
        .pt(px(6.0))
        .pb(px(2.0))
        .text_sm()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(p.fg)
        .child(title.to_string())
        .into_any_element()
}

/// Wrap long error/tooltip text into short lines so hover tooltips never
/// run off the screen beside pane edges.
pub fn wrap_tooltip_text(text: &str) -> String {
    const MAX_CHARS: usize = 58;
    const MAX_LINES: usize = 10;
    let mut lines_out: Vec<String> = Vec::new();
    for raw_line in text.lines() {
        let mut line = String::new();
        for word in raw_line.split_whitespace() {
            if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > MAX_CHARS {
                lines_out.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            if word.chars().count() > MAX_CHARS {
                let mut chunk = String::new();
                for ch in word.chars() {
                    chunk.push(ch);
                    if chunk.chars().count() >= MAX_CHARS {
                        lines_out.push(std::mem::take(&mut chunk));
                    }
                }
                line.push_str(&chunk);
            } else {
                line.push_str(word);
            }
        }
        if !line.is_empty() {
            lines_out.push(line);
        }
    }
    if lines_out.len() > MAX_LINES {
        lines_out.truncate(MAX_LINES);
        lines_out.push("...".to_string());
    }
    lines_out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn gui_settings_layout_and_view_state_roundtrip_encrypted() {
        let dir =
            std::env::temp_dir().join(format!("rustbird-gui-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Mail")).unwrap();
        std::fs::write(
            dir.join("Mail").join(".rustbird-key"),
            rustbird_core::secure::encode_key_file(&[7u8; 32], &[8u8; 32]),
        )
        .unwrap();
        let mut s = GuiSettings::default();
        s.folder_width = 321.0;
        s.list_width = 654.0;
        s.col_from = 141.0;
        s.col_subject = 333.0;
        s.sort_key = "subject".into();
        s.sort_asc = true;
        s.threaded = true;
        s.collapsed_threads = vec!["thread-1".into()];
        s.collapsed_accounts = vec!["acct".into()];
        s.selected_account_id = Some("acct".into());
        s.selected_folder = "acct/Archive".into();
        s.selected_message_id = Some("m-42".into());
        s.folder_scroll_y = -44.0;
        s.list_scroll_y = -180.0;
        s.reading_scroll_y = -12.0;
        s.window_bounds = Some([10.0, 20.0, 1280.0, 820.0]);
        s.storage_format = StorageFormat::Cas;
        s.set_encryption_mode(EncryptionMode::Aes128Gcm);
        s.minimize_to_tray = false;
        s.notifications_enabled = false;
        s.notification_sound = false;
        s.save(&dir);
        let raw = std::fs::read(dir.join("settings.json")).unwrap();
        assert!(rustbird_core::secure::is_vault_data(&raw));
        assert!(!raw.windows(9).any(|w| w == b"acct/Archive"));
        let loaded = GuiSettings::load(&dir);
        assert_eq!(loaded.folder_width, 321.0);
        assert_eq!(loaded.list_width, 654.0);
        assert_eq!(loaded.col_from, 141.0);
        assert_eq!(loaded.col_subject, 333.0);
        assert_eq!(loaded.sort_key, "subject");
        assert!(loaded.sort_asc && loaded.threaded);
        assert_eq!(loaded.collapsed_threads, vec!["thread-1".to_string()]);
        assert_eq!(loaded.collapsed_accounts, vec!["acct".to_string()]);
        assert_eq!(loaded.selected_account_id.as_deref(), Some("acct"));
        assert_eq!(loaded.selected_folder, "acct/Archive");
        assert_eq!(loaded.selected_message_id.as_deref(), Some("m-42"));
        assert_eq!(loaded.folder_scroll_y, -44.0);
        assert_eq!(loaded.list_scroll_y, -180.0);
        assert_eq!(loaded.reading_scroll_y, -12.0);
        assert_eq!(loaded.window_bounds, Some([10.0, 20.0, 1280.0, 820.0]));
        assert_eq!(loaded.storage_format, StorageFormat::Cas);
        assert_eq!(loaded.encryption_mode(), EncryptionMode::Aes128Gcm);
        assert!(!loaded.minimize_to_tray);
        assert!(!loaded.notifications_enabled);
        assert!(!loaded.notification_sound);
        let defaults = GuiSettings::default();
        assert!(defaults.minimize_to_tray);
        assert!(defaults.notifications_enabled);
        assert!(defaults.notification_sound);
        // Older settings.json files without the new keys get the defaults.
        let legacy: GuiSettings = serde_json::from_str("{}").unwrap();
        assert!(
            legacy.minimize_to_tray && legacy.notifications_enabled && legacy.notification_sound
        );
        assert_eq!(
            GuiSettings::default().storage_format,
            StorageFormat::ParquetZeroDuck
        );
        let legacy_storage: GuiSettings =
            serde_json::from_str(r#"{"storage_format":"ParquetDuckDb"}"#).unwrap();
        assert_eq!(legacy_storage.storage_format, StorageFormat::ParquetZeroDuck);
        let legacy_storage_kebab: GuiSettings =
            serde_json::from_str(r#"{"storage_format":"parquet-duckdb"}"#).unwrap();
        assert_eq!(
            legacy_storage_kebab.storage_format,
            StorageFormat::ParquetZeroDuck
        );

        let mut reset = loaded;
        reset.reset_layout();
        assert_eq!(reset.folder_width, 190.0);
        assert_eq!(reset.list_width, 560.0);
        reset.col_from = 99.0;
        reset.reset_columns();
        assert_eq!(reset.col_from, 130.0);
        reset.col_subject = 200.0;
        reset.col_date = 76.0;
        reset.col_size = 64.0;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
