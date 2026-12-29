// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Rustbird Design: the Thunderbird **design-parity** app.
//!
//! Rustbird ships two desktop apps over the same profile/store:
//! - `rustbird-gui` — the functional-parity app.
//! - `rustbird-design` (this crate) — the design-parity app, laid out like
//!   Thunderbird: title bar, tab strip (Mail, Address Book, Calendar,
//!   Tasks, Settings), main toolbar with message actions and global search,
//!   quick-filter bar, resizable three-pane mail view with column headers,
//!   sorting and threaded view, and compose in a separate window.

// Release builds on Windows are GUI-subsystem apps (no console window).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod addressbook;
mod backup;
mod calendar_view;
mod compose;
mod compose_window;
mod mail;
mod settings_tab;
mod tasks_tab;
mod tray;
mod util;

extern crate gpui_kit as gpui;

use compose::*;
use gpui::{
    canvas, div, ease_in_out, hsla, img, point, prelude::FluentBuilder, px, rgb, size, Animation,
    ClickEvent, Modifiers,
    AnimationExt as _, App, AppContext, Bounds, Context, Entity, FocusHandle, Focusable,
    FontWeight, Hsla, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, ObjectFit, ParentElement, PathBuilder, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, Subscription, TaskExt, Window, WindowBounds,
    WindowOptions,
};
use gpui_kit::assets::IconName as KitIcon;
use gpui_kit::component::{
    avatar::Avatar,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    spinner::Spinner,
    switch::Switch,
    theme::{Theme, ThemeMode},
    tooltip::Tooltip,
    Disableable, Icon, Sizable, TitleBar,
};
use rustbird_app::sync::{CalendarSync, SyncEvent, SyncOptions};
use rustbird_calendar::{CalendarStore, StoredCalendar};
use rustbird_core::*;
use rustbird_media::{html_view, pdf, remote_images, signature};
use rustbird_store::{EncryptionScope, Store, ThunderbirdMigration};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use util::*;

/// Result of the deferred startup load (folders, inbox metas, calendars),
/// computed on a background thread so the first frame isn't blocked on it.
pub struct StartupData {
    pub folder: String,
    pub folders: Vec<FolderInfo>,
    pub metas: Vec<MessageMeta>,
    pub calendars: Vec<StoredCalendar>,
    pub migration: ThunderbirdMigration,
}

#[derive(Clone, Default)]
pub struct FolderInfo {
    pub name: String,
    pub unread: usize,
    pub total: usize,
}

pub fn list_source_folders(store: &Store, sources: &[String]) -> Vec<MessageMeta> {
    let mut out = Vec::new();
    for src in sources {
        out.extend(store.list_messages(src).unwrap_or_default());
    }
    out
}

pub fn search_source_folders(
    store: &Store,
    sources: &[String],
    q: &SearchQuery,
) -> Vec<MessageMeta> {
    let mut out = Vec::new();
    for src in sources {
        out.extend(store.search_folder(src, q).unwrap_or_default());
    }
    out
}

/// Interactive multi-folder search: cancellable, capped and never building
/// the Gloda index inline (an up-to-date index is still used).
pub fn search_source_folders_cancellable(
    store: &Store,
    sources: &[String],
    q: &SearchQuery,
    cap: usize,
    cancel: &AtomicBool,
) -> (Vec<MessageMeta>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    for src in sources {
        if cancel.load(Ordering::Relaxed) || out.len() >= cap {
            truncated = true;
            break;
        }
        if let Ok(mut metas) = store.search_folder_cancellable(src, q, cancel) {
            if out.len() + metas.len() > cap {
                truncated = true;
                metas.truncate(cap.saturating_sub(out.len()));
            }
            out.extend(metas);
        }
    }
    out.sort_by_key(|m| std::cmp::Reverse(m.effective_date()));
    out.truncate(cap);
    (out, truncated)
}

/// Run a blocking native dialog on a worker thread and deliver its result
/// back on the GPUI main loop. Native dialogs pump modal messages; calling
/// them inside a GPUI event handler lets timers re-enter the app borrow and
/// panic, so every dialog in the design app goes through this helper.
pub fn run_async_dialog<T, V>(
    cx: &mut Context<V>,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut V, T, &mut Context<V>) + 'static,
) where
    T: Send + 'static,
    V: 'static,
{
    let (tx, rx) = channel::<T>();
    thread::spawn(move || {
        let _ = tx.send(work());
    });
    cx.spawn(async move |this, cx| {
        let mut done = Some(done);
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(60))
                .await;
            let mut finished = false;
            let _ = this.update(cx, |view, cx| match rx.try_recv() {
                Ok(value) => {
                    if let Some(f) = done.take() {
                        f(view, value, cx);
                    }
                    finished = true;
                    cx.notify();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    finished = true;
                }
            });
            if finished {
                break;
            }
        }
    })
    .detach();
}
pub fn spawn_startup_load(
    store: Store,
    profile_dir: PathBuf,
    folder: String,
) -> Receiver<StartupData> {
    let (tx, rx) = channel();
    thread::spawn(move || {
        // Importing a Thunderbird profile used to happen automatically on first
        // start and could leave an account-less flat folder tree. Keep the
        // explicit Settings -> Import Thunderbird action instead.
        let migration = ThunderbirdMigration::default();
        let names = store.list_folders().unwrap_or_default();
        let folder = if !folder.is_empty() && names.iter().any(|n| n == &folder) {
            folder
        } else {
            names
                .iter()
                .find(|n| special_folder(n) == Some(SpecialFolder::Inbox) && n.contains('/'))
                .cloned()
                .or_else(|| {
                    names
                        .iter()
                        .find(|n| special_folder(n) == Some(SpecialFolder::Inbox))
                        .cloned()
                })
                .or_else(|| names.first().cloned())
                .unwrap_or(folder)
        };
        let metas = store.list_messages(&folder).unwrap_or_default();
        let sel_total = metas.len();
        let sel_unread = metas.iter().filter(|m| m.is_unread()).count();
        // Bounded worker pool: a profile with 100+ folders used to spawn one
        // OS thread per folder, which could saturate disk I/O and memory on
        // startup. Keep at most a handful of readers in flight.
        let worker_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 8)
            .min(names.len().max(1));
        let chunk_size = names.len().div_ceil(worker_count).max(1);
        let folders: Vec<FolderInfo> = std::thread::scope(|scope| {
            let handles: Vec<_> = names
                .chunks(chunk_size)
                .map(|chunk| {
                    let store = &store;
                    let folder = &folder;
                    let chunk = chunk.to_vec();
                    scope.spawn(move || {
                        let mut out = Vec::with_capacity(chunk.len());
                        for name in chunk {
                            let (total, unread) = if name == *folder {
                                (sel_total, sel_unread)
                            } else {
                                store.folder_stats(&name).unwrap_or((0, 0))
                            };
                            out.push(FolderInfo {
                                name,
                                unread,
                                total,
                            });
                        }
                        out
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().ok())
                .flatten()
                .collect()
        });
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
        });
    });
    rx
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ComposeAction {
    Send,
    Draft,
    Later,
}

pub struct PendingResult {
    pub text: String,
    pub new_mail: Vec<(String, usize)>,
    pub notify: bool,
    pub sync_account: Option<String>,
    pub sync_errors: Vec<(String, String)>,
    pub attempted_accounts: Vec<String>,
    pub details: Vec<String>,
}

pub struct ReadingCache {
    pub folder: String,
    pub id: String,
    pub width_bucket: i32,
    pub body_html: SharedString,
    pub remote_urls: Arc<Vec<String>>,
    pub subject: SharedString,
    pub html: Option<SharedString>,
    pub html_truncated: bool,
}

pub struct RemoteImagesState {
    pub folder: String,
    pub id: String,
    pub total: usize,
    pub loading: bool,
    pub images: html_view::InlineImages,
    pub failed: usize,
}

pub type LoadedMessage = (String, String, Result<Message, String>);

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SortKey {
    #[default]
    Date,
    From,
    Subject,
    Size,
    Read,
    Star,
}

impl SortKey {
    pub fn as_str(self) -> &'static str {
        match self {
            SortKey::Date => "date",
            SortKey::From => "from",
            SortKey::Subject => "subject",
            SortKey::Size => "size",
            SortKey::Read => "read",
            SortKey::Star => "star",
        }
    }
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> SortKey {
        match s.trim().to_ascii_lowercase().as_str() {
            "from" => SortKey::From,
            "subject" => SortKey::Subject,
            "size" => SortKey::Size,
            "read" => SortKey::Read,
            "star" => SortKey::Star,
            _ => SortKey::Date,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PaneKind {
    Folder,
    List,
}

#[derive(Clone, Copy)]
pub struct PaneDrag {
    pub kind: PaneKind,
    pub start_x: f32,
    pub start_width: f32,
}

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

/// State of the in-app PDF viewer and signature editor (opened from a PDF
/// attachment). Viewing is the default; signing is entered explicitly.
struct PdfEditorState {
    attachment_idx: usize,
    filename: String,
    pdf_bytes: Vec<u8>,
    pages: Vec<pdf::RenderedPage>,
    page_idx: usize,
    preview_dir: PathBuf,
    signing: bool,
    zoom: f32,
    /// Viewer window size in logical pixels (resizable by dragging the corner).
    view_w: f32,
    view_h: f32,
    selected_sig: Option<String>,
    /// Temporary preview image for the current stamp (saved signature or text).
    stamp_preview: Option<PathBuf>,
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

/// Deterministic on-screen preview size for the current page (logical px),
/// scaled by the viewer zoom (1.0 = fit page).
fn pdf_preview_size(ed: &PdfEditorState) -> (f32, f32) {
    let geom = ed.pages[ed.page_idx].geometry;
    let sidebar = if ed.signing { 336.0f32 } else { 0.0f32 };
    let max_w = (ed.view_w - sidebar - 56.0).max(220.0);
    let max_h = (ed.view_h - 46.0 - 52.0).max(180.0);
    let base = (max_w / geom.width.max(1.0))
        .min(max_h / geom.height.max(1.0))
        .max(0.01);
    let scale = base * ed.zoom.clamp(0.5, 3.0);
    (geom.width * scale, geom.height * scale)
}

/// Fit a normalized placement rectangle to the signature's aspect ratio,
/// keeping its center and width where possible.
fn pdf_fit_placement(rect: [f32; 4], sig_dims: (u32, u32), geom: &pdf::PageGeometry) -> [f32; 4] {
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReadingMenuTarget {
    Body,
    Subject,
    Sender,
}

#[derive(Clone, Copy, Debug)]
pub struct ReadingMenuState {
    pub x: f32,
    pub y: f32,
    pub target: ReadingMenuTarget,
}

#[derive(Clone, Debug)]
pub struct FolderMenuState {
    pub x: f32,
    pub y: f32,
    pub name: String,
}

const UNDO_STACK_CAP: usize = 100;

#[derive(Clone)]
struct UndoMove {
    id: String,
    from: String,
    to: String,
}

#[derive(Clone)]
struct UndoRestore {
    folder: String,
    raw: Vec<u8>,
    flags: Flags,
}

#[derive(Clone)]
struct UndoFlag {
    folder: String,
    id: String,
    old: Flags,
}

#[derive(Clone, Default)]
struct UndoEntry {
    label: String,
    moves: Vec<UndoMove>,
    restores: Vec<UndoRestore>,
    flags: Vec<UndoFlag>,
}

pub struct DesignApp {
    pub profile_dir: PathBuf,
    pub store: Store,
    pub profile: Profile,
    pub address_book: AddressBook,
    pub folders: Vec<FolderInfo>,
    pub selected_folder: String,
    pub selected_account: Option<String>,
    pub collapsed_accounts: HashSet<String>,
    /// Whether the virtual "Folders" group inside All accounts is expanded.
    pub all_accounts_folders_open: bool,
    pub saved_searches: SavedSearches,
    pub selected_search: Option<String>,
    pub metas: Vec<MessageMeta>,
    pub selected_id: Option<String>,
    /// Extra rows selected with Ctrl/Shift-click or Ctrl+A.
    pub multi_selected: HashSet<String>,
    pub selection_anchor: Option<String>,
    /// Message operations that can be rolled back with Ctrl+Z, newest last.
    undo_stack: Vec<UndoEntry>,
    pub message: Option<Message>,
    pub search: String,
    pub quick_filter: String,
    pub filter_unread: bool,
    pub filter_starred: bool,
    pub filter_attachments: bool,
    pub sort_key: SortKey,
    pub sort_asc: bool,
    pub threaded: bool,
    pub collapsed_threads: HashSet<String>,
    pub status: String,
    pub hovered_link: Option<String>,
    pub settings: GuiSettings,
    pub settings_section: SettingsSection,
    pub view: AppView,
    pub applied_mode: Option<ThemeMode>,
    pub auto_sync_done: bool,
    pub show_html_source: bool,
    pub show_event_editor: bool,
    pub show_new_folder: bool,
    pub new_folder_name: String,
    pub folder_rename_target: Option<String>,
    pub folder_delete_target: Option<String>,
    pub show_quick_filter: bool,
    pub folder_collapsed: bool,
    pub show_move_menu: bool,
    pub context_menu: Option<(f32, f32)>,
    pub folder_menu: Option<FolderMenuState>,
    pub reading_menu: Option<ReadingMenuState>,
    pub confirm_delete: bool,
    pub show_about: bool,
    pub backup_key_popup: Option<String>,
    pub backup_import_pending: Option<PathBuf>,
    pub backup_rekey_path: Option<PathBuf>,
    pub backup_key: String,
    pub mcp_server: Option<rustbird_mcp::HttpServer>,
    /// Saved PDF signature library (`<profile>/signatures.json`).
    pub signatures: Vec<signature::SavedSignature>,
    /// Open in-app PDF signature editor, if any.
    pdf_editor: Option<PdfEditorState>,
    pub pdf_resize: Option<(f32, f32, f32, f32)>,
    pub pdf_sig_text: String,
    pub pdf_text: String,
    pub calendars: Vec<StoredCalendar>,
    pub selected_calendar: String,
    pub cal_year: i64,
    pub cal_month: u32,
    pub cal_selected_day: i64,
    pub cal_form: CalForm,
    pub cal_new_name: String,
    pub task_title: String,
    pub task_due: String,
    pub reminded: HashSet<String>,
    pub last_reminder_check: i64,
    pub addr_search: String,
    pub contact_name: String,
    pub contact_email: String,
    pub contact_phone: String,
    pub contact_edit_id: Option<String>,
    pub account_form: AccountForm,
    pub account_edit_id: Option<String>,
    pub account_drag_target: Option<String>,
    pub pending: Option<Receiver<PendingResult>>,
    pub pending_label: String,
    /// Whether the shared background-poll task is currently running.
    pub poll_active: bool,
    pub sync_timer_gen: u64,
    pub reading_cache: Option<ReadingCache>,
    pub pending_mailto: Arc<Mutex<Option<String>>>,
    pub remote: Option<RemoteImagesState>,
    pub search_gen: u64,
    pub search_rx: Option<Receiver<(u64, Vec<MessageMeta>, bool)>>,
    pub search_cancel: Option<Arc<AtomicBool>>,
    pub search_gate: Arc<Mutex<()>>,
    pub loading_list: bool,
    pub quick_gen: u64,
    pub quick_rx: Option<Receiver<(u64, String, HashSet<String>)>>,
    pub quick_cancel: Option<Arc<AtomicBool>>,
    pub quick_content_key: String,
    pub quick_content_ids: HashSet<String>,
    pub quick_content_rev: u64,
    pub quick_loading: bool,
    /// Cached filtered/sorted rows; invalidated by the state fingerprint in
    /// `RowsKey` so re-renders (resize, scroll, hover) do not re-sort 5k rows.
    pub rows_cache: Option<(crate::mail::RowsKey, Arc<Vec<crate::mail::MailRow>>)>,
    pub metas_rev: u64,
    pub gloda_reconciling: Arc<AtomicBool>,
    pub sync_errors: HashMap<String, String>,
    pub sync_details: Vec<String>,
    pub last_account_test: HashMap<String, String>,
    pub show_sync_details: bool,
    pub show_key_rotation: bool,
    pub key_scope: Option<EncryptionScope>,
    pub key_scope_rx: Option<Receiver<EncryptionScope>>,
    pub rotation_progress: Option<Arc<rustbird_store::KeyRotationProgress>>,
    pub key_export_note: Option<String>,
    pub startup_notice: Option<String>,
    pub pending_storage_format: Option<StorageFormat>,
    pub layout_dirty: bool,
    pub idle_rx: Option<Receiver<String>>,
    pub idle_cancel: Option<Arc<AtomicBool>>,
    /// Accounts reported by push mail while another sync is running.
    pub idle_pending_accounts: HashSet<String>,
    pub startup_rx: Option<Receiver<StartupData>>,
    pub message_rx: Option<Receiver<LoadedMessage>>,
    pub first_frame_rendered: bool,
    pub next_frame_armed: bool,
    pub folder_width: f32,
    pub list_width: f32,
    pub drag: Option<PaneDrag>,
    pub col_from: f32,
    pub col_subject: f32,
    pub col_date: f32,
    pub col_size: f32,
    pub col_drag: Option<(SortKey, f32, f32)>,
    pub compose_dirty: Arc<AtomicBool>,
    pub compose_status: Arc<Mutex<Option<String>>>,
    pub compose_windows: usize,
    /// Raw Windows HWND of the main window (for tray show/hide).
    pub main_hwnd: Option<isize>,
    pub tray_available: bool,
    pub tray_hidden: bool,
    // GPUI state
    pub focus_handle: FocusHandle,
    pub active_field: Option<FieldId>,
    pub inputs: HashMap<FieldId, Entity<InputState>>,
    pub _input_subs: Vec<Subscription>,
    pub focus_request: Option<FieldId>,
    pub blur_request: bool,
    pub list_scroll: gpui::UniformListScrollHandle,
    pub folder_scroll: ScrollHandle,
    pub account_scroll: ScrollHandle,
    pub reading_scroll: ScrollHandle,
    pub overlay_scroll: ScrollHandle,
    pub cal_scroll: ScrollHandle,
    pub cal_scroll_pending: std::cell::Cell<bool>,
}

impl Focusable for DesignApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl DesignApp {
    pub fn new(
        profile_dir: PathBuf,
        cx: &mut Context<Self>,
        startup_rx: Option<Receiver<StartupData>>,
    ) -> DesignApp {
        let store = Store::new(profile_dir.join("Mail"));
        load_profile_env(&profile_dir);
        rustbird_core::secure::encrypt_known_profile_files(&profile_dir);
        let settings = GuiSettings::load(&profile_dir);
        let initial_sort = SortKey::from_str(&settings.sort_key);
        let initial_folder = if settings.selected_folder.trim().is_empty() {
            FOLDER_INBOX.to_string()
        } else {
            settings.selected_folder.clone()
        };
        let initial_account = settings.selected_account_id.clone();
        let initial_threaded = settings.threaded;
        let initial_sort_asc = settings.sort_asc;
        let initial_collapsed_threads: HashSet<String> =
            settings.collapsed_threads.iter().cloned().collect();
        let initial_collapsed_accounts: HashSet<String> =
            settings.collapsed_accounts.iter().cloned().collect();
        let folder_width = settings.folder_width.clamp(160.0, 420.0);
        let list_width = settings.list_width.clamp(260.0, 760.0);
        let col_from = settings.col_from.clamp(40.0, 600.0);
        let col_subject = settings.col_subject.clamp(40.0, 600.0);
        let col_date = settings.col_date.clamp(40.0, 600.0);
        let col_size = settings.col_size.clamp(40.0, 600.0);
        store.set_encryption_mode(settings.encryption_mode());
        store.set_storage_format(settings.storage_format);
        let _ = store.init();
        let mut profile = Profile::load(&profile_dir);
        let cred_report = rustbird_app::thunderbird_creds::auto_import_missing_credentials(
            &profile_dir,
            &mut profile,
        );
        let startup_notice = if cred_report.accounts_updated > 0 {
            load_profile_env(&profile_dir);
            Some(format!(
                "Imported Thunderbird sign-ins: {}",
                cred_report.summary()
            ))
        } else {
            None
        };
        let saved_searches = SavedSearches::load(&profile_dir);
        let address_book = AddressBook::load(&profile_dir);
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
        let signatures = signature::load_signatures(&profile_dir);
        let mut app = DesignApp {
            profile_dir,
            store,
            profile,
            address_book,
            folders: Vec::new(),
            selected_folder: initial_folder,
            selected_account: initial_account,
            collapsed_accounts: initial_collapsed_accounts,
            all_accounts_folders_open: false,
            saved_searches,
            selected_search: None,
            metas: Vec::new(),
            selected_id: None,
            multi_selected: HashSet::new(),
            selection_anchor: None,
            undo_stack: Vec::new(),
            message: None,
            search: String::new(),
            quick_filter: String::new(),
            filter_unread: false,
            filter_starred: false,
            filter_attachments: false,
            sort_key: initial_sort,
            sort_asc: initial_sort_asc,
            threaded: initial_threaded,
            collapsed_threads: initial_collapsed_threads,
            status: "Loading...".to_string(),
            hovered_link: None,
            view: AppView::Mail,
            settings,
            settings_section: SettingsSection::default(),
            applied_mode: None,
            auto_sync_done: false,
            show_html_source: false,
            show_event_editor: false,
            show_new_folder: false,
            new_folder_name: String::new(),
            folder_rename_target: None,
            folder_delete_target: None,
            show_quick_filter: true,
            folder_collapsed: false,
            show_move_menu: false,
            context_menu: None,
            folder_menu: None,
            reading_menu: None,
            confirm_delete: false,
            show_about: false,
            backup_key_popup: None,
            backup_import_pending: None,
            backup_rekey_path: None,
            backup_key: String::new(),
            mcp_server: None,
            signatures,
            pdf_editor: None,
            pdf_resize: None,
            pdf_sig_text: String::new(),
            pdf_text: String::new(),
            calendars,
            selected_calendar,
            cal_year,
            cal_month,
            cal_selected_day,
            cal_form,
            cal_new_name: String::new(),
            task_title: String::new(),
            task_due: format_ymd(cal_selected_day),
            reminded: HashSet::new(),
            last_reminder_check: 0,
            addr_search: String::new(),
            contact_name: String::new(),
            contact_email: String::new(),
            contact_phone: String::new(),
            contact_edit_id: None,
            account_form: AccountForm::default(),
            account_edit_id: None,
            account_drag_target: None,
            pending: None,
            pending_label: String::new(),
            poll_active: false,
            sync_timer_gen: 0,
            reading_cache: None,
            pending_mailto: Default::default(),
            remote: None,
            search_gen: 0,
            search_rx: None,
            search_cancel: None,
            search_gate: Arc::new(Mutex::new(())),
            loading_list: false,
            quick_gen: 0,
            quick_rx: None,
            quick_cancel: None,
            quick_content_key: String::new(),
            quick_content_ids: HashSet::new(),
            quick_content_rev: 0,
            quick_loading: false,
            rows_cache: None,
            metas_rev: 0,
            gloda_reconciling: Arc::new(AtomicBool::new(false)),
            sync_errors: HashMap::new(),
            sync_details: Vec::new(),
            last_account_test: HashMap::new(),
            show_sync_details: false,
            show_key_rotation: false,
            key_scope: None,
            key_scope_rx: None,
            rotation_progress: None,
            key_export_note: None,
            startup_notice,
            pending_storage_format: None,
            layout_dirty: false,
            idle_rx: None,
            idle_cancel: None,
            idle_pending_accounts: HashSet::new(),
            startup_rx: None,
            message_rx: None,
            first_frame_rendered: false,
            next_frame_armed: false,
            folder_width,
            list_width,
            drag: None,
            col_from,
            col_subject,
            col_date,
            col_size,
            col_drag: None,
            compose_dirty: Arc::new(AtomicBool::new(false)),
            compose_status: Arc::new(Mutex::new(None)),
            compose_windows: 0,
            main_hwnd: None,
            tray_available: false,
            tray_hidden: false,
            focus_handle: cx.focus_handle(),
            active_field: None,
            inputs: HashMap::new(),
            _input_subs: Vec::new(),
            focus_request: None,
            blur_request: false,
            list_scroll: gpui::UniformListScrollHandle::new(),
            folder_scroll: ScrollHandle::new(),
            account_scroll: ScrollHandle::new(),
            reading_scroll: ScrollHandle::new(),
            overlay_scroll: ScrollHandle::new(),
            cal_scroll: ScrollHandle::new(),
            cal_scroll_pending: std::cell::Cell::new(true),
        };
        // Restore saved scroll offsets for the mail panes.
        if let Some(saved) = app.settings.window_bounds {
            let _ = saved;
        }
        if app.settings.folder_scroll_y != 0.0 {
            app.folder_scroll
                .set_offset(point(px(0.0), px(app.settings.folder_scroll_y)));
        }
        if app.settings.list_scroll_y != 0.0 {
            app.list_scroll
                .0
                .borrow()
                .base_handle
                .set_offset(point(px(0.0), px(app.settings.list_scroll_y)));
        }
        if app.settings.cal_scroll_y != 0.0 {
            app.cal_scroll
                .set_offset(point(px(0.0), px(app.settings.cal_scroll_y)));
        }
        if app.settings.overlay_scroll_y != 0.0 {
            app.overlay_scroll
                .set_offset(point(px(0.0), px(app.settings.overlay_scroll_y)));
        }
        if app.settings.account_scroll_y != 0.0 {
            app.account_scroll
                .set_offset(point(px(0.0), px(app.settings.account_scroll_y)));
        }
        app.start_startup_load(cx, startup_rx);
        app.restart_sync_timer(cx);
        app.start_compose_watcher(cx);
        app.start_tray_poll(cx);
        if app.settings.mcp_enabled {
            app.start_mcp();
        }
        app
    }

    pub fn start_startup_load(
        &mut self,
        cx: &mut Context<Self>,
        rx: Option<Receiver<StartupData>>,
    ) {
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

    pub fn start_idle_watcher(&mut self) {
        if self.idle_rx.is_some() || !self.settings.idle_watch_enabled {
            return;
        }
        load_profile_env(&self.profile_dir);
        let mut profile = self.profile.clone();
        profile.accounts.retain(|a| {
            a.imap.is_some() && rustbird_app::accounts::has_usable_credentials(&self.profile_dir, a)
        });
        if profile.accounts.is_empty() {
            return;
        }
        let (tx, rx) = channel();
        let dir = self.profile_dir.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_for_thread = cancel.clone();
        thread::spawn(move || {
            rustbird_app::sync::watch_imap_cancellable_accounts(
                &dir,
                &profile,
                tx,
                cancel_for_thread,
            )
        });
        self.idle_rx = Some(rx);
        self.idle_cancel = Some(cancel);
    }

    pub fn start_mcp(&mut self) {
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

    pub fn stop_mcp(&mut self) {
        if let Some(mut server) = self.mcp_server.take() {
            server.shutdown();
        }
    }

    pub fn start_compose_watcher(&mut self, cx: &mut Context<Self>) {
        let dirty = self.compose_dirty.clone();
        let status = self.compose_status.clone();
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            let alive = this
                .update(cx, |app, cx| {
                    if let Ok(mut slot) = status.lock() {
                        if let Some(s) = slot.take() {
                            app.set_status(s);
                            cx.notify();
                        }
                    }
                    if dirty.swap(false, Ordering::SeqCst) {
                        app.profile = Profile::load(&app.profile_dir);
                        app.refresh_folders();
                        app.refresh_messages();
                        cx.notify();
                    }
                    if app.capture_view_state() || app.layout_dirty {
                        app.layout_dirty = false;
                        app.settings.save(&app.profile_dir);
                    }
                    true
                })
                .unwrap_or(false);
            if !alive {
                break;
            }
        })
        .detach();
    }

    pub fn restart_sync_timer(&mut self, cx: &mut Context<Self>) {
        self.sync_timer_gen += 1;
        let gen = self.sync_timer_gen;
        let minutes = self.settings.sync_interval_minutes;
        if minutes == 0 {
            return;
        }
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_secs(u64::from(minutes) * 60))
                .await;
            let alive = this
                .update(cx, |app, cx| {
                    if app.sync_timer_gen != gen {
                        return false;
                    }
                    if app.pending.is_none() && !app.profile.accounts.is_empty() {
                        app.start_sync(cx, true);
                    }
                    true
                })
                .unwrap_or(false);
            if !alive {
                break;
            }
        })
        .detach();
    }

    pub fn set_sync_interval(&mut self, minutes: u32, cx: &mut Context<Self>) {
        self.settings.sync_interval_minutes = minutes;
        self.save_settings();
        self.restart_sync_timer(cx);
    }

    pub fn save_settings(&self) {
        self.settings.save(&self.profile_dir);
    }

    pub fn set_theme_pref(&mut self, pref: ThemePref, _cx: &mut Context<Self>) {
        self.settings.theme = pref;
        self.save_settings();
        self.applied_mode = None;
    }

    /// Capture live pane/column widths, selection, sort/thread state and
    /// scroll offsets into settings. Returns true when anything changed.
    pub fn capture_view_state(&mut self) -> bool {
        let mut changed = false;
        let mut set_f32 = |slot: &mut f32, value: f32| {
            if (*slot - value).abs() > 0.5 {
                *slot = value;
                changed = true;
            }
        };
        set_f32(&mut self.settings.folder_width, self.folder_width);
        set_f32(&mut self.settings.list_width, self.list_width);
        set_f32(&mut self.settings.col_from, self.col_from);
        set_f32(&mut self.settings.col_subject, self.col_subject);
        set_f32(&mut self.settings.col_date, self.col_date);
        set_f32(&mut self.settings.col_size, self.col_size);
        let folder_scroll = self.folder_scroll.offset().y.as_f32();
        set_f32(&mut self.settings.folder_scroll_y, folder_scroll);
        let list_scroll = self.list_scroll.0.borrow().base_handle.offset().y.as_f32();
        set_f32(&mut self.settings.list_scroll_y, list_scroll);
        let reading_scroll = self.reading_scroll.offset().y.as_f32();
        set_f32(&mut self.settings.reading_scroll_y, reading_scroll);
        let cal_scroll = self.cal_scroll.offset().y.as_f32();
        set_f32(&mut self.settings.cal_scroll_y, cal_scroll);
        let overlay_scroll = self.overlay_scroll.offset().y.as_f32();
        set_f32(&mut self.settings.overlay_scroll_y, overlay_scroll);
        let account_scroll = self.account_scroll.offset().y.as_f32();
        set_f32(&mut self.settings.account_scroll_y, account_scroll);
        let sort = self.sort_key.as_str().to_string();
        if self.settings.sort_key != sort {
            self.settings.sort_key = sort;
            changed = true;
        }
        if self.settings.sort_asc != self.sort_asc {
            self.settings.sort_asc = self.sort_asc;
            changed = true;
        }
        if self.settings.threaded != self.threaded {
            self.settings.threaded = self.threaded;
            changed = true;
        }
        let collapsed_threads: Vec<String> = self.collapsed_threads.iter().cloned().collect();
        if self.settings.collapsed_threads != collapsed_threads {
            self.settings.collapsed_threads = collapsed_threads;
            changed = true;
        }
        let collapsed_accounts: Vec<String> = self.collapsed_accounts.iter().cloned().collect();
        if self.settings.collapsed_accounts != collapsed_accounts {
            self.settings.collapsed_accounts = collapsed_accounts;
            changed = true;
        }
        if self.settings.selected_account_id != self.selected_account {
            self.settings.selected_account_id = self.selected_account.clone();
            changed = true;
        }
        if self.settings.selected_folder != self.selected_folder {
            self.settings.selected_folder = self.selected_folder.clone();
            changed = true;
        }
        if self.settings.selected_message_id != self.selected_id {
            self.settings.selected_message_id = self.selected_id.clone();
            changed = true;
        }
        changed
    }

    /// Mirror the current pane/column widths into settings and save them so
    /// mail layout changes survive tab switches and app restarts.
    pub fn persist_layout(&mut self) {
        self.capture_view_state();
        self.layout_dirty = false;
        self.settings.save(&self.profile_dir);
    }

    pub fn reset_layout(&mut self, columns_only: bool) {
        if columns_only {
            self.settings.reset_columns();
        } else {
            self.settings.reset_layout();
        }
        self.folder_width = self.settings.folder_width.clamp(160.0, 420.0);
        self.list_width = self.settings.list_width.clamp(260.0, 760.0);
        self.col_from = self.settings.col_from;
        self.col_subject = self.settings.col_subject;
        self.col_date = self.settings.col_date;
        self.col_size = self.settings.col_size;
        self.persist_layout();
        self.set_status(if columns_only {
            "Column widths reset"
        } else {
            "Mail layout reset"
        });
    }

    pub fn set_status(&mut self, s: impl Into<String>) {
        self.status = s.into();
    }

    pub fn all_accounts_enabled(&self) -> bool {
        self.settings.show_all_accounts && !self.profile.accounts.is_empty()
    }

    /// Real store folders merged by a virtual All accounts special folder.
    pub fn all_accounts_special_sources(&self, sp: SpecialFolder) -> Vec<String> {
        let mut out = Vec::new();
        for acc in &self.profile.accounts {
            let prefix = acc.folder_prefix();
            let prefix_slash = format!("{}/", prefix);
            for f in &self.folders {
                if !f.name.starts_with(&prefix_slash) {
                    continue;
                }
                let remainder = strip_account_prefix(&f.name, &prefix);
                if remainder.contains('/') {
                    continue;
                }
                if special_folder(&f.name) == Some(sp) && !out.contains(&f.name) {
                    out.push(f.name.clone());
                }
            }
        }
        out
    }

    /// Store folders that back `name` (one entry for real folders, one or
    /// more for All accounts virtual folders).
    pub fn source_folders_for(&self, name: &str) -> Vec<String> {
        if let Some(actual) = all_accounts_custom_actual(name) {
            if self.folders.iter().any(|f| f.name == actual) {
                return vec![actual.to_string()];
            }
            return Vec::new();
        }
        if is_all_accounts_merged_special(name) {
            return special_folder(name)
                .map(|sp| self.all_accounts_special_sources(sp))
                .unwrap_or_default();
        }
        vec![name.to_string()]
    }

    pub fn folder_is_available(&self, name: &str) -> bool {
        if is_all_accounts_folder(name) {
            return self.all_accounts_enabled() && !self.source_folders_for(name).is_empty();
        }
        self.folders.iter().any(|f| f.name == name)
    }

    pub fn folder_info_for(&self, name: &str) -> Option<FolderInfo> {
        if is_all_accounts_folder(name) {
            let sources = self.source_folders_for(name);
            let mut total = 0usize;
            let mut unread = 0usize;
            for src in &sources {
                if let Some(f) = self.folders.iter().find(|f| &f.name == src) {
                    total += f.total;
                    unread += f.unread;
                }
            }
            return Some(FolderInfo {
                name: name.to_string(),
                unread,
                total,
            });
        }
        self.folders.iter().find(|f| f.name == name).cloned()
    }

    pub fn list_folder_metas(&self, folder: &str) -> Vec<MessageMeta> {
        let sources = self.source_folders_for(folder);
        list_source_folders(&self.store, &sources)
    }

    pub fn search_folder_metas(&self, folder: &str, q: &SearchQuery) -> Vec<MessageMeta> {
        let sources = self.source_folders_for(folder);
        search_source_folders(&self.store, &sources, q)
    }

    pub fn selected_account_is_all(&self) -> bool {
        self.all_accounts_enabled()
            && (self.selected_account.as_deref() == Some(ALL_ACCOUNTS_ID)
                || is_all_accounts_folder(&self.selected_folder))
    }

    pub fn refresh_folders(&mut self) {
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
        if self.selected_search.is_none() && !self.folder_is_available(&self.selected_folder) {
            if let Some(f) = self.default_folder() {
                self.selected_folder = f;
            }
        }
        if is_all_accounts_folder(&self.selected_folder) && self.all_accounts_enabled() {
            self.selected_account = Some(ALL_ACCOUNTS_ID.to_string());
        } else if let Some(acc) = self.account_for_folder(&self.selected_folder) {
            self.selected_account = Some(acc.id.clone());
        }
    }

    pub fn account_for_folder(&self, name: &str) -> Option<&Account> {
        let name = all_accounts_custom_actual(name).unwrap_or(name);
        let (prefix, _) = name.split_once('/')?;
        self.profile
            .accounts
            .iter()
            .find(|a| a.folder_prefix() == prefix)
    }

    pub fn selected_account_prefix(&self) -> Option<String> {
        if let Some(id) = &self.selected_account {
            if id != ALL_ACCOUNTS_ID {
                if let Some(a) = self.profile.accounts.iter().find(|a| &a.id == id) {
                    return Some(a.folder_prefix());
                }
            }
        }
        let actual = all_accounts_custom_actual(&self.selected_folder)
            .unwrap_or(self.selected_folder.as_str());
        if let Some((prefix, _)) = actual.split_once('/') {
            if prefix != ALL_ACCOUNTS_PREFIX
                && self
                    .profile
                    .accounts
                    .iter()
                    .any(|a| a.folder_prefix() == prefix)
            {
                return Some(prefix.to_string());
            }
        }
        self.profile.accounts.first().map(|a| a.folder_prefix())
    }

    pub fn default_folder(&self) -> Option<String> {
        if let Some(prefix) = self.selected_account_prefix() {
            let inbox = format!("{}/{}", prefix, FOLDER_INBOX);
            if self.folders.iter().any(|f| f.name == inbox) {
                return Some(inbox);
            }
            if let Some(f) = self
                .folders
                .iter()
                .find(|f| f.name.starts_with(&format!("{}/", prefix)))
            {
                return Some(f.name.clone());
            }
        }
        self.folders
            .iter()
            .find(|f| special_folder(&f.name) == Some(SpecialFolder::Inbox))
            .map(|f| f.name.clone())
            .or_else(|| self.folders.first().map(|f| f.name.clone()))
    }

    pub fn folder_display_path(&self, name: &str) -> String {
        if is_all_accounts_merged_special(name) {
            return format!("All accounts / {}", folder_leaf(name));
        }
        if let Some(actual) = all_accounts_custom_actual(name) {
            return format!("All accounts / {}", self.all_accounts_custom_label(actual));
        }
        if let Some(rest) = name.strip_prefix("local_folders/") {
            return format!("Local Folders / {}", rest);
        }
        if let Some((prefix, rest)) = name.split_once('/') {
            if let Some(acc) = self
                .profile
                .accounts
                .iter()
                .find(|a| a.folder_prefix() == prefix)
            {
                return format!("{} / {}", acc.email, rest);
            }
        }
        name.to_string()
    }

    pub fn active_saved_search(&self) -> Option<&SavedSearch> {
        self.selected_search
            .as_ref()
            .and_then(|id| self.saved_searches.searches.iter().find(|s| &s.id == id))
    }

    pub fn selected_message_folder(&self) -> String {
        self.selected_id
            .as_ref()
            .and_then(|id| self.metas.iter().find(|m| &m.id == id))
            .map(|m| m.folder.to_string())
            .unwrap_or_else(|| self.selected_folder.clone())
    }

    pub fn run_query(&self, q: &SearchQuery, saved: Option<&SavedSearch>) -> Vec<MessageMeta> {
        match saved {
            Some(s) => match &s.folder {
                Some(f) if is_all_accounts_folder(f) => self.search_folder_metas(f, q),
                Some(f) => self.store.search_folder(f, q).unwrap_or_default(),
                None => self.store.search_all(q).unwrap_or_default(),
            },
            None => self.search_folder_metas(&self.selected_folder, q),
        }
    }

    pub fn save_current_search(&mut self) {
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

    pub fn delete_saved_search(&mut self, id: &str) {
        if self.saved_searches.remove(id) {
            let _ = self.saved_searches.save(&self.profile_dir);
            if self.selected_search.as_deref() == Some(id) {
                self.selected_search = None;
                if !self.folder_is_available(&self.selected_folder) {
                    if let Some(f) = self.default_folder() {
                        self.selected_folder = f;
                    }
                }
                self.selected_id = None;
                self.message = None;
                self.reading_cache = None;
                self.refresh_messages();
            }
        }
    }

    pub fn select_saved_search(&mut self, id: &str, cx: &mut Context<Self>) {
        self.selected_search = Some(id.to_string());
        self.selected_id = None;
        self.message = None;
        self.hovered_link = None;
        self.reading_menu = None;
        self.reading_cache = None;
        self.list_scroll
            .scroll_to_item_strict(0, gpui::ScrollStrategy::Top);
        self.cancel_search();
        self.search_gen += 1;
        let gen = self.search_gen;
        self.search_rx = None;
        self.metas.clear();
        self.loading_list = true;
        self.search_cancel = Some(Arc::new(AtomicBool::new(false)));
        self.dispatch_search(gen, cx);
    }

    pub fn inbox_unread(&self) -> usize {
        self.folders
            .iter()
            .filter(|f| special_folder(&f.name) == Some(SpecialFolder::Inbox))
            .map(|f| f.unread)
            .sum()
    }

    pub fn refresh_messages(&mut self) {
        let saved = self.active_saved_search().cloned();
        let metas = if let Some(s) = &saved {
            let mut q = SearchQuery::parse(&s.query);
            if !self.search.trim().is_empty() {
                q.terms.extend(SearchQuery::parse(&self.search).terms);
            }
            self.run_query(&q, Some(s))
        } else if self.search.trim().is_empty() {
            self.list_folder_metas(&self.selected_folder)
        } else {
            let q = SearchQuery::parse(&self.search);
            self.store.search_all(&q).unwrap_or_default()
        };
        self.apply_metas(metas);
    }

    pub fn apply_metas_inner(&mut self, metas: Vec<MessageMeta>) -> bool {
        self.loading_list = false;
        let available: HashSet<&str> = metas.iter().map(|m| m.id.as_str()).collect();
        self.multi_selected.retain(|id| available.contains(id.as_str()));
        if self.multi_selected.is_empty() {
            self.selection_anchor = None;
        }
        self.metas = metas;
        self.metas_rev = self.metas_rev.wrapping_add(1);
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

    pub fn apply_metas(&mut self, metas: Vec<MessageMeta>) {
        if self.apply_metas_inner(metas) {
            self.load_selected(false);
        }
    }

    pub fn apply_metas_deferred(&mut self, metas: Vec<MessageMeta>, cx: &mut Context<Self>) {
        if self.apply_metas_inner(metas) {
            self.load_selected_async(cx);
        }
    }

    pub fn load_selected_async(&mut self, cx: &mut Context<Self>) {
        self.hovered_link = None;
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

    pub fn create_folder_from_input(&mut self) {
        let name = self.new_folder_name.trim().to_string();
        let rename_from = self.folder_rename_target.take();
        if name.is_empty() {
            self.show_new_folder = false;
            return;
        }
        if let Some(old) = rename_from {
            let parent = old.rsplit_once('/').map(|(p, _)| p.to_string());
            let target = match parent {
                Some(p) => format!("{}/{}", p, name),
                None => name.clone(),
            };
            if target == old {
                self.new_folder_name.clear();
                self.show_new_folder = false;
                self.blur_fields();
                return;
            }
            if self.store.folder_exists(&target) {
                self.set_status(format!("Folder \"{}\" already exists", target));
                self.folder_rename_target = Some(old);
                return;
            }
            if let Err(e) = self.store.create_folder(&target) {
                self.set_status(format!("Rename failed: {}", e));
                self.folder_rename_target = Some(old);
                return;
            }
            let ids: Vec<String> = self
                .store
                .list_messages(&old)
                .unwrap_or_default()
                .into_iter()
                .map(|m| m.id)
                .collect();
            for id in ids {
                let _ = self.store.move_message(&old, &id, &target);
            }
            let _ = self.store.delete_folder(&old);
            let was_selected = self.selected_folder == old;
            self.new_folder_name.clear();
            self.show_new_folder = false;
            self.refresh_folders();
            if was_selected {
                self.select_folder(&target);
            }
            self.blur_fields();
            self.set_status(format!("Renamed folder to \"{}\"", target));
            return;
        }
        match self.store.create_folder(&name) {
            Ok(()) => {
                self.new_folder_name.clear();
                self.show_new_folder = false;
                self.refresh_folders();
                self.select_folder(&name);
                self.blur_fields();
                self.set_status(format!("Created folder \"{}\"", name));
            }
            Err(e) => self.set_status(format!("Create folder failed: {}", e)),
        }
    }

    pub fn start_rename_folder(&mut self, name: &str) {
        let leaf = name.rsplit('/').next().unwrap_or(name).to_string();
        self.folder_rename_target = Some(name.to_string());
        self.show_new_folder = true;
        self.new_folder_name = leaf;
        self.focus_request = Some(FieldId::NewFolder);
    }

    pub fn move_selected_to(&mut self, target: &str) {
        let targets = self.selected_targets();
        if targets.is_empty() {
            return;
        }
        let target_display = self.folder_display_path(target);
        let target_special = special_folder(target);
        let prefix_of = |folder: &str| folder.split_once('/').map(|(p, _)| p.to_string());
        let target_prefix = prefix_of(target);
        let mut undo = UndoEntry::default();
        let mut moved = 0usize;
        let mut skipped = 0usize;
        let mut last_err: Option<String> = None;
        for (folder, id) in &targets {
            // A special destination follows each row into its own account
            // (Move To > Inbox moves every account's row to its own Inbox).
            let dest = if let Some(sp) = target_special {
                sibling_special_folder(folder, canonical_special_folder(sp))
            } else if folder == target {
                continue;
            } else if prefix_of(folder) == target_prefix {
                target.to_string()
            } else {
                skipped += 1;
                continue;
            };
            if &dest == folder {
                continue;
            }
            if !self.store.folder_exists(&dest) {
                if let Err(e) = self.store.create_folder(&dest) {
                    last_err = Some(e.to_string());
                    continue;
                }
            }
            match self.store.move_message(folder, id, &dest) {
                Ok(()) => {
                    moved += 1;
                    undo.moves.push(UndoMove {
                        id: id.clone(),
                        from: folder.clone(),
                        to: dest,
                    });
                }
                Err(e) => last_err = Some(e.to_string()),
            }
        }
        self.show_move_menu = false;
        if moved > 0 {
            undo.label = format!("Move to {}", folder_leaf(target));
            self.push_undo(undo);
            self.selected_id = None;
            self.multi_selected.clear();
            self.selection_anchor = None;
            self.message = None;
            self.reading_cache = None;
            self.set_status(format!(
                "Moved {} message(s) to {}{}",
                moved,
                target_display,
                if skipped > 0 {
                    format!("; {} skipped (other account)", skipped)
                } else {
                    String::new()
                }
            ));
            self.refresh_folders();
            self.refresh_messages();
        } else if let Some(e) = last_err {
            self.set_status(format!("Move failed: {}", e));
        } else if skipped > 0 {
            self.set_status("Cannot move messages to another account's folder");
        }
    }

    /// Move the selected message(s) into their own account's Inbox and add
    /// each sender to the address book so future mail from that sender is
    /// never filtered as junk.
    pub fn move_back_to_inbox(&mut self) {
        let targets = self.selected_targets();
        if targets.is_empty() {
            return;
        }
        let mut undo = UndoEntry::default();
        let mut moved = 0usize;
        let mut already_inbox = 0usize;
        let mut failed = 0usize;
        let mut trusted = 0usize;
        for (folder, id) in &targets {
            let source_msg = self
                .message
                .as_ref()
                .filter(|m| m.id == *id && m.folder == *folder)
                .cloned()
                .or_else(|| self.store.read_message(folder, id).ok());
            let inbox = sibling_special_folder(folder, FOLDER_INBOX);
            if folder != &inbox {
                let result = if special_folder(folder) == Some(SpecialFolder::Junk) {
                    self.store
                        .mark_not_junk(&self.profile_dir, folder, id)
                        .map(|_| ())
                } else {
                    if !self.store.folder_exists(&inbox) {
                        let _ = self.store.create_folder(&inbox);
                    }
                    self.store.move_message(folder, id, &inbox)
                };
                match result {
                    Ok(()) => {
                        moved += 1;
                        undo.moves.push(UndoMove {
                            id: id.clone(),
                            from: folder.clone(),
                            to: inbox,
                        });
                    }
                    Err(_) => failed += 1,
                }
            } else {
                already_inbox += 1;
            }
            if let Some(msg) = source_msg {
                for addr in &msg.from {
                    let email = addr.email.trim();
                    if email.is_empty() {
                        continue;
                    }
                    let known = self.address_book.contacts.iter().any(|c| {
                        c.emails.iter().any(|e| e.eq_ignore_ascii_case(email))
                    });
                    let name = addr
                        .name
                        .clone()
                        .filter(|n| !n.trim().is_empty())
                        .unwrap_or_else(|| email.to_string());
                    self.address_book.upsert(Contact {
                        id: String::new(),
                        name,
                        emails: vec![email.to_string()],
                        phones: Vec::new(),
                        org: None,
                        notes: None,
                    });
                    if !known {
                        trusted += 1;
                    }
                }
            }
        }
        if trusted > 0 {
            let _ = self.address_book.save(&self.profile_dir);
        }
        self.show_move_menu = false;
        if moved > 0 {
            undo.label = "Move back to Inbox".to_string();
            self.push_undo(undo);
        }
        if moved > 0 || trusted > 0 || failed > 0 {
            self.selected_id = None;
            self.multi_selected.clear();
            self.selection_anchor = None;
            self.message = None;
            self.reading_cache = None;
            self.refresh_folders();
            self.refresh_messages();
        }
        let mut status = format!(
            "Moved {} message(s) back to Inbox",
            moved + already_inbox
        );
        if trusted > 0 {
            status.push_str(&format!("; {} sender(s) trusted", trusted));
        }
        if failed > 0 {
            status.push_str(&format!("; {} failed", failed));
        }
        self.set_status(status);
    }

    pub fn save_message_eml(&mut self, cx: &mut Context<Self>) {
        let Some(msg) = self.message.clone() else {
            return;
        };
        let data = match self.store.read_raw(&msg.folder, &msg.id) {
            Ok(d) => d,
            Err(e) => {
                self.set_status(format!("Read failed: {}", e));
                return;
            }
        };
        let base = if msg.subject.trim().is_empty() {
            "message".to_string()
        } else {
            pdf_safe_name(&msg.subject)
        };
        let default_name = format!("{}.eml", base);
        run_async_dialog(
            cx,
            move || {
                rfd::FileDialog::new()
                    .set_file_name(&default_name)
                    .add_filter("Email", &["eml"])
                    .save_file()
            },
            move |app, path, _cx| {
                if let Some(path) = path {
                    match std::fs::write(&path, &data) {
                        Ok(()) => app.set_status(format!("Saved {}", path.display())),
                        Err(e) => app.set_status(format!("Save failed: {}", e)),
                    }
                }
            },
        );
    }

    fn sync_selected_account_for(&mut self, name: &str) {
        if is_all_accounts_folder(name) && self.all_accounts_enabled() {
            self.selected_account = Some(ALL_ACCOUNTS_ID.to_string());
        } else if let Some(acc) = self.account_for_folder(name) {
            self.selected_account = Some(acc.id.clone());
        }
    }

    pub fn select_folder(&mut self, name: &str) {
        self.selected_folder = name.to_string();
        self.sync_selected_account_for(name);
        self.selected_search = None;
        self.selected_id = None;
        self.message = None;
        self.hovered_link = None;
        self.reading_menu = None;
        self.reading_cache = None;
        self.list_scroll
            .scroll_to_item_strict(0, gpui::ScrollStrategy::Top);
        self.refresh_messages();
        self.prewarm_search_text_async();
    }

    pub fn select_folder_async(&mut self, name: &str, cx: &mut Context<Self>) {
        self.selected_folder = name.to_string();
        self.sync_selected_account_for(name);
        self.selected_search = None;
        self.selected_id = None;
        self.message = None;
        self.hovered_link = None;
        self.reading_menu = None;
        self.reading_cache = None;
        self.list_scroll
            .scroll_to_item_strict(0, gpui::ScrollStrategy::Top);
        self.reload_visible_async(cx, true);
        self.prewarm_search_text_async();
    }

    /// Warm the quick-filter body index for the folders backing the current
    /// list, on a background thread, without touching the UI thread.
    pub fn prewarm_search_text_async(&self) {
        let store = self.store.clone();
        let sources = self.current_list_sources();
        thread::spawn(move || {
            for src in &sources {
                let _ = store.prewarm_search_text_index(src);
            }
        });
    }

    pub fn load_selected(&mut self, mark_seen: bool) {
        self.message_rx = None;
        self.hovered_link = None;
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
                    self.metas_rev = self.metas_rev.wrapping_add(1);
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
        if self.message.is_some() {
            self.prefetch_around_selection();
        }
    }

    /// Warm the decoded-message cache for nearby list rows in the background
    /// so rapid j/k/arrow navigation never waits on disk or decryption.
    pub fn prefetch_around_selection(&mut self) {
        let folder = self.selected_message_folder();
        let rows = self.visible_rows();
        let mut ids: Vec<String> = Vec::with_capacity(rows.len());
        for row in rows.iter() {
            match row {
                crate::mail::MailRow::Message(i) => {
                    if let Some(m) = self.metas.get(*i) {
                        ids.push(m.id.clone());
                    }
                }
                crate::mail::MailRow::Thread { members, .. } => {
                    if let Some(&i) = members.first() {
                        if let Some(m) = self.metas.get(i) {
                            ids.push(m.id.clone());
                        }
                    }
                }
            }
        }
        if ids.is_empty() {
            return;
        }
        let pos = self
            .selected_id
            .as_ref()
            .and_then(|id| ids.iter().position(|x| x == id))
            .unwrap_or(0);
        let start = pos.saturating_sub(2);
        let end = (pos + 3).min(ids.len());
        let selected = self.selected_id.clone();
        let prefetch: Vec<String> = ids[start..end]
            .iter()
            .filter(|id| Some(*id) != selected.as_ref())
            .cloned()
            .collect();
        if prefetch.is_empty() {
            return;
        }
        let store = self.store.clone();
        thread::spawn(move || store.prefetch_messages(&folder, &prefetch));
    }

    pub fn select_message(&mut self, id: &str) {
        self.selected_id = Some(id.to_string());
        self.reading_menu = None;
        self.load_selected(self.settings.mark_read_on_open);
    }

    pub fn select_message_async(&mut self, id: &str, cx: &mut Context<Self>) {
        self.selected_id = Some(id.to_string());
        self.reading_menu = None;
        self.load_selected_async(cx);
    }

    pub fn visible_message_ids(&mut self) -> Vec<String> {
        let rows = self.visible_rows();
        let mut ids = Vec::new();
        for row in rows.iter() {
            match row {
                crate::mail::MailRow::Message(i) => {
                    if let Some(m) = self.metas.get(*i) {
                        ids.push(m.id.clone());
                    }
                }
                crate::mail::MailRow::Thread { members, .. } => {
                    if let Some(&i) = members.first() {
                        if let Some(m) = self.metas.get(i) {
                            ids.push(m.id.clone());
                        }
                    }
                }
            }
        }
        ids
    }

    /// Normal click selects one row; Ctrl/Cmd-click toggles rows; Shift-click
    /// selects a contiguous range. Reading happens off the UI thread.
    pub fn handle_message_click(
        &mut self,
        id: &str,
        mods: Modifiers,
        cx: &mut Context<Self>,
    ) {
        self.blur_fields();
        let ctrl = mods.control || mods.platform;
        let shift = mods.shift;
        if ctrl {
            if self.multi_selected.is_empty() {
                if let Some(cur) = self.selected_id.clone() {
                    if cur != id {
                        self.multi_selected.insert(cur);
                    }
                }
            }
            if !self.multi_selected.insert(id.to_string()) {
                self.multi_selected.remove(id);
            }
            if self.multi_selected.is_empty() {
                self.selected_id = None;
                self.message = None;
            } else {
                self.selected_id = Some(id.to_string());
            }
            self.selection_anchor = Some(id.to_string());
            self.reading_menu = None;
            return;
        }
        if shift {
            let ids = self.visible_message_ids();
            let anchor = self
                .selection_anchor
                .clone()
                .or_else(|| self.selected_id.clone());
            if let Some(anchor) = anchor {
                if let (Some(ai), Some(bi)) = (
                    ids.iter().position(|x| x == &anchor),
                    ids.iter().position(|x| x == id),
                ) {
                    self.multi_selected.clear();
                    for k in ai.min(bi)..=ai.max(bi) {
                        self.multi_selected.insert(ids[k].clone());
                    }
                    self.selected_id = Some(id.to_string());
                    self.reading_menu = None;
                    return;
                }
            }
        }
        self.multi_selected.clear();
        self.selection_anchor = Some(id.to_string());
        self.select_message_async(id, cx);
    }

    pub fn selected_targets(&self) -> Vec<(String, String)> {
        let ids: Vec<String> = if !self.multi_selected.is_empty() {
            self.metas
                .iter()
                .filter(|m| self.multi_selected.contains(&m.id))
                .map(|m| m.id.clone())
                .collect()
        } else if let Some(id) = &self.selected_id {
            vec![id.clone()]
        } else {
            Vec::new()
        };
        ids.into_iter()
            .filter_map(|id| {
                // Every row in a merged All accounts view carries the real
                // store folder it came from.  Never fall back to the virtual
                // `__all_accounts__/...` name: the move/delete and its
                // outbound sync operation must target that account's folder.
                if let Some(meta) = self.metas.iter().find(|m| m.id == id) {
                    return Some((meta.folder.to_string(), id));
                }
                (!is_all_accounts_folder(&self.selected_folder))
                    .then(|| (self.selected_folder.clone(), id))
            })
            .collect()
    }

    /// Move the message-list selection by `delta` rows (arrow keys).
    pub fn select_adjacent(&mut self, delta: i32, cx: &mut Context<Self>) {
        let rows = self.visible_rows();
        let mut ids: Vec<String> = Vec::new();
        let mut row_of_id: HashMap<String, usize> = HashMap::new();
        for (row_idx, row) in rows.iter().enumerate() {
            match row {
                crate::mail::MailRow::Message(i) => {
                    let id = self.metas[*i].id.clone();
                    row_of_id.insert(id.clone(), row_idx);
                    ids.push(id);
                }
                crate::mail::MailRow::Thread { members, .. } => {
                    if let Some(&i) = members.first() {
                        let id = self.metas[i].id.clone();
                        row_of_id.insert(id.clone(), row_idx);
                        ids.push(id);
                    }
                }
            }
        }
        if ids.is_empty() {
            return;
        }
        let cur = self
            .selected_id
            .as_ref()
            .and_then(|id| ids.iter().position(|x| x == id));
        let next = match cur {
            Some(pos) => (pos as i32 + delta).clamp(0, ids.len() as i32 - 1) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    ids.len() - 1
                }
            }
        };
        let id = ids[next].clone();
        if let Some(row_idx) = row_of_id.get(&id) {
            self.list_scroll
                .scroll_to_item(*row_idx, gpui::ScrollStrategy::Center);
        }
        self.multi_selected.clear();
        self.selection_anchor = Some(id.clone());
        self.select_message_async(&id, cx);
    }

    pub fn act_selected(&mut self, op: &str, cx: &mut Context<Self>) {
        let targets = self.selected_targets();
        if targets.is_empty() {
            return;
        }
        let visible_before = self.visible_message_ids();
        let primary_before = self.selected_id.clone();
        let count = targets.len();
        let mut ok_ids: Vec<String> = Vec::new();
        let mut last_err: Option<String> = None;
        let mut training: Option<(u32, u32)> = None;
        let mut undo = UndoEntry::default();

        if op == "flag" || op == "read" {
            let mask = if op == "flag" {
                Flags::FLAGGED
            } else {
                Flags::SEEN
            };
            for (folder, id) in &targets {
                let old = self
                    .metas
                    .iter()
                    .find(|m| m.id == *id)
                    .map(|m| m.flags);
                match self.store.toggle_flags(folder, id, mask) {
                    Ok(_) => {
                        ok_ids.push(id.clone());
                        if let Some(old) = old {
                            undo.flags.push(UndoFlag {
                                folder: folder.clone(),
                                id: id.clone(),
                                old,
                            });
                        }
                    }
                    Err(e) => last_err = Some(e.to_string()),
                }
            }
            if !ok_ids.is_empty() {
                let done: HashSet<&str> = ok_ids.iter().map(|s| s.as_str()).collect();
                if let Some(m) = &mut self.message {
                    if done.contains(m.id.as_str()) {
                        m.flags.toggle(mask);
                    }
                }
                for meta in self.metas.iter_mut() {
                    if done.contains(meta.id.as_str()) {
                        meta.flags.toggle(mask);
                    }
                }
                self.metas_rev = self.metas_rev.wrapping_add(1);
                if op == "read" {
                    self.refresh_folders();
                }
                undo.label = if op == "flag" {
                    "Star".to_string()
                } else {
                    "Read state".to_string()
                };
                self.push_undo(undo);
            }
        } else {
            // Expunging from Trash is irreversible in the store, so keep the
            // raw message in the undo entry before deleting it.
            let mut restore_data: HashMap<(String, String), (Vec<u8>, Flags)> = HashMap::new();
            if op == "delete" {
                for (folder, id) in &targets {
                    if special_folder(folder) != Some(SpecialFolder::Trash) {
                        continue;
                    }
                    if let Ok(raw) = self.store.read_raw(folder, id) {
                        let flags = self
                            .metas
                            .iter()
                            .find(|m| m.id == *id)
                            .map(|m| m.flags)
                            .or_else(|| self.store.read_message(folder, id).ok().map(|m| m.flags))
                            .unwrap_or_default();
                        restore_data.insert((folder.clone(), id.clone()), (raw, flags));
                    }
                }
                match self.store.delete_messages(&targets) {
                    Ok(ids) => ok_ids = ids,
                    Err(e) => last_err = Some(e.to_string()),
                }
            }
            let loop_targets: Vec<(String, String)> = if op == "delete" {
                Vec::new()
            } else {
                targets.clone()
            };
            for (folder, id) in &loop_targets {
                let result = match op {
                    "archive" => {
                        let archive = sibling_special_folder(folder, FOLDER_ARCHIVE);
                        if !self.store.folder_exists(&archive) {
                            let _ = self.store.create_folder(&archive);
                        }
                        self.store.move_message(folder, id, &archive)
                    }
                    "junk" => self.store.mark_junk(&self.profile_dir, folder, id).map(|c| {
                        training = Some(c);
                    }),
                    "notjunk" => self
                        .store
                        .mark_not_junk(&self.profile_dir, folder, id)
                        .map(|c| {
                            training = Some(c);
                        }),
                    _ => Ok(()),
                };
                match result {
                    Ok(()) => ok_ids.push(id.clone()),
                    Err(e) => last_err = Some(e.to_string()),
                }
            }
            if !ok_ids.is_empty() {
                let done: HashSet<&str> = ok_ids.iter().map(|s| s.as_str()).collect();
                let done_targets: HashSet<(String, String)> = targets
                    .iter()
                    .filter(|(_, id)| done.contains(id.as_str()))
                    .cloned()
                    .collect();
                let mut missing_folder = false;
                for (folder, id) in &targets {
                    if !done.contains(id.as_str()) {
                        continue;
                    }
                    let Some(meta) = self.metas.iter().find(|m| m.id.as_str() == id.as_str()).cloned() else {
                        continue;
                    };
                    let was_unread = meta.is_unread();
                    if let Some(info) = self.folders.iter_mut().find(|f| f.name == *folder) {
                        info.total = info.total.saturating_sub(1);
                        if was_unread {
                            info.unread = info.unread.saturating_sub(1);
                        }
                    }
                    let dest = match op {
                        "delete" if special_folder(folder) != Some(SpecialFolder::Trash) => {
                            Some(sibling_special_folder(folder, FOLDER_TRASH))
                        }
                        "archive" => Some(sibling_special_folder(folder, FOLDER_ARCHIVE)),
                        "junk" => Some(sibling_special_folder(folder, FOLDER_JUNK)),
                        "notjunk" => Some(sibling_special_folder(folder, FOLDER_INBOX)),
                        _ => None,
                    };
                    if op == "delete" && special_folder(folder) == Some(SpecialFolder::Trash) {
                        if let Some((raw, flags)) =
                            restore_data.get(&(folder.clone(), id.clone())).cloned()
                        {
                            undo.restores.push(UndoRestore {
                                folder: folder.clone(),
                                raw,
                                flags,
                            });
                        }
                    } else if let Some(dest) = &dest {
                        undo.moves.push(UndoMove {
                            id: id.clone(),
                            from: folder.clone(),
                            to: dest.clone(),
                        });
                    }
                    if let Some(dest) = dest {
                        if let Some(info) = self.folders.iter_mut().find(|f| f.name == dest) {
                            info.total += 1;
                            if was_unread {
                                info.unread += 1;
                            }
                        } else {
                            missing_folder = true;
                        }
                    }
                }
                self.metas.retain(|m| {
                    !done_targets.contains(&(m.folder.to_string(), m.id.clone()))
                });
                self.metas_rev = self.metas_rev.wrapping_add(1);
                self.multi_selected.clear();
                self.selection_anchor = None;
                if self
                    .selected_id
                    .as_ref()
                    .is_some_and(|id| done.contains(id.as_str()))
                {
                    // Advance to the next visible row in place (or the previous
                    // one when deleting the tail) so repeated Delete keeps
                    // walking through the list instead of jumping to the top.
                    let remaining: HashSet<&str> =
                        self.metas.iter().map(|m| m.id.as_str()).collect();
                    let anchor_pos = primary_before
                        .as_ref()
                        .and_then(|id| visible_before.iter().position(|x| x == id));
                    let mut next_id: Option<String> = None;
                    if let Some(pos) = anchor_pos {
                        next_id = visible_before[pos + 1..]
                            .iter()
                            .find(|id| {
                                !done.contains(id.as_str()) && remaining.contains(id.as_str())
                            })
                            .cloned();
                        if next_id.is_none() {
                            next_id = visible_before[..pos]
                                .iter()
                                .rev()
                                .find(|id| {
                                    !done.contains(id.as_str()) && remaining.contains(id.as_str())
                                })
                                .cloned();
                        }
                    }
                    self.selected_id =
                        next_id.or_else(|| self.metas.first().map(|m| m.id.clone()));
                    if self.selected_id.is_some() {
                        // Keep the current reading pane (and its buttons in
                        // place) until the next message arrives asynchronously.
                        self.load_selected_async(cx);
                    } else {
                        self.message = None;
                        self.reading_cache = None;
                    }
                }
                if missing_folder {
                    self.refresh_folders();
                }
                undo.label = match op {
                    "delete" => "Delete",
                    "archive" => "Archive",
                    "junk" => "Mark as Junk",
                    "notjunk" => "Move back to Inbox",
                    other => other,
                }
                .to_string();
                self.push_undo(undo);
            }
        }

        if let Some(e) = last_err {
            if ok_ids.is_empty() {
                self.set_status(format!("{} failed: {}", op, e));
                return;
            }
        }
        if ok_ids.is_empty() {
            return;
        }
        if count > 1 {
            self.set_status(format!("{}: {} message(s)", op, ok_ids.len()));
        } else {
            let id = &ok_ids[0];
            let suffix = training
                .map(|(ham, spam)| format!(" (training: {} ham / {} spam)", ham, spam))
                .unwrap_or_default();
            self.set_status(format!(
                "{}: message {}{}",
                op,
                &id[..id.len().min(12)],
                suffix
            ));
        }
    }

    fn push_undo(&mut self, entry: UndoEntry) {
        if entry.moves.is_empty() && entry.restores.is_empty() && entry.flags.is_empty() {
            return;
        }
        if self.undo_stack.len() >= UNDO_STACK_CAP {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(entry);
    }

    /// Roll back the newest message operation. Repeating Ctrl+Z walks the
    /// stack in reverse order, including moves, deletes, expunges from Trash,
    /// and flag/read toggles.
    pub fn undo_last(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.undo_stack.pop() else {
            self.set_status("Nothing to undo");
            return;
        };
        let mut touched = 0usize;
        let mut failed = 0usize;
        let mut restored_ids: Vec<String> = Vec::new();
        for mv in &entry.moves {
            if !self.store.folder_exists(&mv.from) {
                let _ = self.store.create_folder(&mv.from);
            }
            match self.store.move_message(&mv.to, &mv.id, &mv.from) {
                Ok(()) => {
                    touched += 1;
                    restored_ids.push(mv.id.clone());
                }
                Err(_) => failed += 1,
            }
        }
        for restore in &entry.restores {
            if !self.store.folder_exists(&restore.folder) {
                let _ = self.store.create_folder(&restore.folder);
            }
            match self
                .store
                .add_message(&restore.folder, &restore.raw, restore.flags)
            {
                Ok(id) => {
                    touched += 1;
                    restored_ids.push(id);
                }
                Err(_) => failed += 1,
            }
        }
        for flag in &entry.flags {
            match self.store.set_flags(&flag.folder, &flag.id, flag.old) {
                Ok(()) => {
                    touched += 1;
                    restored_ids.push(flag.id.clone());
                }
                Err(_) => failed += 1,
            }
        }
        self.multi_selected.clear();
        self.selection_anchor = None;
        let wanted = restored_ids.first().cloned();
        self.selected_id = wanted.clone();
        self.message = None;
        self.reading_cache = None;
        self.refresh_folders();
        self.refresh_messages();
        if let Some(id) = wanted.filter(|id| self.metas.iter().any(|m| &m.id == id)) {
            self.selected_id = Some(id);
            self.selection_anchor = self.selected_id.clone();
            self.load_selected_async(cx);
        }
        let mut status = if touched > 0 {
            format!("Undo {}: {} message(s)", entry.label.to_lowercase(), touched)
        } else {
            format!("Could not undo {}", entry.label.to_lowercase())
        };
        if failed > 0 {
            status.push_str(&format!(" ({} failed)", failed));
        }
        self.set_status(status);
    }

    pub fn default_account_id(&self) -> String {
        self.profile
            .accounts
            .first()
            .map(|a| a.id.clone())
            .unwrap_or_default()
    }

    pub fn compose_new(&mut self, cx: &mut Context<Self>) {
        if self.profile.accounts.is_empty() {
            self.view = AppView::Settings;
            self.set_status("Add an account first (Settings → Accounts)");
            return;
        }
        let account_id = self.default_account_id();
        let state = match ComposeState::load_autosave(&self.profile_dir) {
            Some(saved) => {
                let mut state = saved.into_state(&self.profile_dir);
                if state.account_id.is_empty()
                    || !self
                        .profile
                        .accounts
                        .iter()
                        .any(|a| a.id == state.account_id)
                {
                    state.account_id = account_id;
                }
                if let Ok(mut slot) = self.compose_status.lock() {
                    *slot = Some("Restored autosaved draft".to_string());
                }
                state
            }
            None => ComposeState::new(account_id),
        };
        compose_window::open_compose_window(
            self.profile_dir.clone(),
            self.store.clone(),
            self.profile.clone(),
            state,
            self.compose_dirty.clone(),
            self.compose_status.clone(),
            cx,
        );
        self.compose_windows += 1;
    }

    pub fn compose_reply(&mut self, all: bool, cx: &mut Context<Self>) {
        let Some(msg) = self.message.as_ref() else {
            return;
        };
        let state = reply_state(self.default_account_id(), msg, all);
        compose_window::open_compose_window(
            self.profile_dir.clone(),
            self.store.clone(),
            self.profile.clone(),
            state,
            self.compose_dirty.clone(),
            self.compose_status.clone(),
            cx,
        );
        self.compose_windows += 1;
    }

    pub fn compose_forward(&mut self, cx: &mut Context<Self>) {
        let Some(msg) = self.message.as_ref() else {
            return;
        };
        let state = forward_state(self.default_account_id(), msg);
        compose_window::open_compose_window(
            self.profile_dir.clone(),
            self.store.clone(),
            self.profile.clone(),
            state,
            self.compose_dirty.clone(),
            self.compose_status.clone(),
            cx,
        );
        self.compose_windows += 1;
    }

    /// Open the key-rotation confirmation/progress dialog after measuring the
    /// store scope in the background.
    pub fn open_key_rotation_dialog(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            self.set_status("Wait for the current operation to finish");
            return;
        }
        self.dismiss_menus();
        self.show_move_menu = false;
        self.show_about = false;
        self.confirm_delete = false;
        self.show_sync_details = false;
        self.show_key_rotation = true;
        self.key_scope = None;
        let store = self.store.clone();
        let (tx, rx) = channel::<EncryptionScope>();
        self.key_scope_rx = Some(rx);
        thread::spawn(move || {
            let scope = store.encryption_scope().unwrap_or_default();
            let _ = tx.send(scope);
        });
        self.set_status("Measuring the mail store before rotating the key...");
        self.start_poll(cx);
    }

    /// Trigger envelope rotation (`rewrite = false`, fast key rewrap) or the
    /// full per-folder re-encryption/repair pass (`rewrite = true`).
    pub fn start_rotate_encryption_key(&mut self, rewrite: bool, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        self.show_key_rotation = false;
        self.dismiss_menus();
        let progress = Arc::new(rustbird_store::KeyRotationProgress::default());
        self.rotation_progress = Some(progress.clone());
        let (tx, rx) = channel::<PendingResult>();
        let store = self.store.clone();
        thread::spawn(move || {
            let text = match store.rotate_key_with_progress(rewrite, Some(progress)) {
                Ok(rot) if rot.envelope_only => format!(
                    "OK: Encryption key rotated: master key rewrapped for {} folder(s) in {} ms (no mail rewritten)",
                    rot.folders, rot.duration_ms
                ),
                Ok(rot) => format!(
                    "OK: Re-encrypted {} message(s) across {} folder(s) ({} bytes) in {} ms",
                    rot.messages, rot.folders, rot.bytes, rot.duration_ms
                ),
                Err(e) => format!("ERR: Key rotation failed: {}", e),
            };
            let _ = tx.send(PendingResult {
                text,
                new_mail: Vec::new(),
                notify: false,
                sync_account: None,
                sync_errors: Vec::new(),
                attempted_accounts: Vec::new(),
                details: Vec::new(),
            });
        });
        self.pending = Some(rx);
        self.pending_label = "Rotating key...".to_string();
        self.set_status(if rewrite {
            "Re-encrypting every folder with a fresh key..."
        } else {
            "Rotating the encryption key (rewrapping data key)..."
        });
        self.start_poll(cx);
    }

    pub fn rotate_encryption_key(&mut self, cx: &mut Context<Self>) {
        self.open_key_rotation_dialog(cx);
    }

    /// Save a recovery copy of the profile key material (master + wrapped
    /// data key) to a user-chosen location.
    pub fn export_recovery_key(&mut self, cx: &mut Context<Self>) {
        let key_text = self.store.export_recovery_key();
        let key_path = self.store.key_path();
        run_async_dialog(
            cx,
            move || -> Option<(PathBuf, String, PathBuf)> {
                let path = rfd::FileDialog::new()
                    .set_title("Export Bloodbird recovery key")
                    .set_file_name("rustbird-recovery-key.txt")
                    .add_filter("Bloodbird recovery key", &["txt", "key"])
                    .save_file()?;
                match std::fs::write(&path, key_text.as_bytes()) {
                    Ok(()) => {
                        rustbird_core::secure::restrict_file_permissions(&path);
                        Some((path, key_text, key_path))
                    }
                    Err(_) => None,
                }
            },
            |app, result, cx| {
                if let Some((path, _, key_path)) = result {
                    app.key_export_note = Some(path.to_string_lossy().into_owned());
                    app.set_status(format!(
                        "Recovery key exported to {} - keep it offline; losing both this and {} loses encrypted mail",
                        path.display(),
                        key_path.display()
                    ));
                } else {
                    app.set_status("Recovery key export failed or was cancelled");
                }
                cx.notify();
            },
        );
    }

    /// Confirm/scope overlay for key rotation.
    pub fn key_rotation_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let mode = self.store.encryption_mode();
        let mode_label = match mode {
            EncryptionMode::None => "None (plain text)",
            EncryptionMode::Aes128Gcm => "AES-128-GCM",
            EncryptionMode::Aes256Gcm => "AES-256-GCM",
        };
        let last = self.store.last_rotation();
        let last_text = match last {
            Some(m) => {
                let when = rustbird_mime::format_date(m.last_rotated);
                format!(
                    "Last rotated {} ({})",
                    when,
                    if m.kind == "rewrite" {
                        "full rewrite"
                    } else {
                        "envelope"
                    }
                )
            }
            None => "No key rotation recorded yet".to_string(),
        };
        let scope_text = match self.key_scope {
            Some(scope) => format!(
                "{} folder(s), {} message(s), {} stored",
                scope.folders,
                scope.messages,
                fmt_size(scope.bytes)
            ),
            None => "Measuring store scope...".to_string(),
        };
        let warning = "Losing Mail/.rustbird-key makes encrypted mail and saved profile data unrecoverable. Export a recovery key and keep it offline.";
        let body = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child("Encryption key rotation"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child(format!("Current encryption: {mode_label}")),
            )
            .child(div().text_xs().text_color(p.fg).child(scope_text))
            .child(div().text_xs().text_color(p.muted).child(last_text))
            .child(
                div()
                    .rounded_md()
                    .bg(p.soft)
                    .px(px(10.0))
                    .py(px(8.0))
                    .text_xs()
                    .text_color(p.muted)
                    .child("Fast rotation generates a fresh master key and rewraps the data key: no mail is rewritten and disk usage does not double. Full rewrite generates a brand-new data key and re-encrypts every folder (useful for repair/migration); existing files are backed up until the swap succeeds."),
            )
            .child(
                div()
                    .rounded_md()
                    .bg(p.danger_bg)
                    .px(px(10.0))
                    .py(px(8.0))
                    .text_xs()
                    .text_color(p.danger)
                    .child(warning),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(self.button(
                        "key-rotate-fast",
                        "Rotate key (fast)",
                        BtnStyle::Primary,
                        self.pending.is_none(),
                        cx,
                        |app, cx| app.start_rotate_encryption_key(false, cx),
                    ))
                    .child(self.button(
                        "key-rotate-rewrite",
                        "Full re-encrypt & repair",
                        BtnStyle::Normal,
                        self.pending.is_none(),
                        cx,
                        |app, cx| app.start_rotate_encryption_key(true, cx),
                    ))
                    .child(self.button(
                        "key-rotate-export",
                        "Export recovery key...",
                        BtnStyle::Normal,
                        self.pending.is_none(),
                        cx,
                        |app, cx| app.export_recovery_key(cx),
                    ))
                    .child(self.button(
                        "key-rotate-cancel",
                        "Cancel",
                        BtnStyle::Normal,
                        true,
                        cx,
                        |app, _cx| {
                            app.show_key_rotation = false;
                            app.key_scope_rx = None;
                            app.set_status("Key rotation cancelled");
                        },
                    )),
            );
        div()
            .id("key-rotation-overlay")
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(0.0, 0.0, 0.0, 0.45))
            .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_ev, _w, cx| cx.stop_propagation())
            .child(
                div()
                    .w(px(560.0))
                    .max_w(gpui::relative(0.92))
                    .rounded_lg()
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .shadow_2xl()
                    .child(body),
            )
            .into_any_element()
    }

    pub fn start_sync(&mut self, cx: &mut Context<Self>, notify: bool) {
        self.start_sync_for(None, cx, notify);
    }

    pub fn start_sync_for(
        &mut self,
        only_accounts: Option<Vec<String>>,
        cx: &mut Context<Self>,
        notify: bool,
    ) {
        if self.pending.is_some() {
            return;
        }
        load_profile_env(&self.profile_dir);
        if self.profile.accounts.is_empty() {
            self.view = AppView::Settings;
            self.set_status("No accounts configured - add one in Settings");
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
            let accounts: Vec<Account> = match &only_accounts {
                Some(ids) => profile
                    .accounts
                    .iter()
                    .filter(|a| ids.iter().any(|id| id == &a.id))
                    .cloned()
                    .collect(),
                None => profile.accounts.clone(),
            };
            let attempted_accounts: Vec<String> = accounts.iter().map(|a| a.id.clone()).collect();
            let mut parts: Vec<String> = Vec::new();
            let mut details: Vec<String> = Vec::new();
            let mut new_mail: Vec<(String, usize)> = Vec::new();
            let mut sync_errors: Vec<(String, String)> = Vec::new();
            let result =
                rustbird_app::sync::sync_accounts(&store, &dir, &accounts, &opts, &mut |ev| {
                    let line = ev.to_string();
                    parts.push(line.clone());
                    details.push(line);
                    match ev {
                        SyncEvent::Mail { account, new, .. } => {
                            if *new > 0 {
                                new_mail.push((account.clone(), *new));
                            }
                        }
                        SyncEvent::Error { account, error } => {
                            sync_errors.push((account.clone(), error.clone()));
                        }
                        _ => {}
                    }
                });
            let text = match result {
                Ok(_) if parts.is_empty() => {
                    "OK: Sync complete (no servers configured)".to_string()
                }
                Ok(_) => format!("OK: {}", parts.join(" · ")),
                Err(e) if !parts.is_empty() => format!("{} · ERR: {}", parts.join(" · "), e),
                Err(e) => format!("ERR: {}", e),
            };
            let _ = std::fs::write(dir.join("last-sync.log"), &text);
            let _ = tx.send(PendingResult {
                text,
                new_mail,
                notify,
                sync_account: None,
                sync_errors,
                attempted_accounts,
                details,
            });
        });
        self.pending = Some(rx);
        self.pending_label = "Syncing...".to_string();
        self.set_status("Syncing...");
        self.start_poll(cx);
    }

    /// Immediately convert every folder to a chosen storage format and remove
    /// the old format's files. Runs in the background while the app stays open;
    /// the store I/O lock keeps readers/writers consistent during the swap.
    pub fn change_storage_format(&mut self, format: StorageFormat, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            self.set_status("Wait for the current operation to finish");
            return;
        }
        let (tx, rx) = channel::<PendingResult>();
        let store = self.store.clone();
        thread::spawn(move || {
            let text = match store.convert_storage_format(format) {
                Ok(c) if c.folders == 0 => {
                    "OK: Storage format unchanged; no duplicate format files were found".to_string()
                }
                Ok(c) => format!(
                    "OK: Storage format replaced: converted {} folder(s), {} message(s) and removed old format files",
                    c.folders, c.messages
                ),
                Err(e) => format!("ERR: Storage format conversion failed: {}", e),
            };
            let _ = tx.send(PendingResult {
                text,
                new_mail: Vec::new(),
                notify: false,
                sync_account: None,
                sync_errors: Vec::new(),
                attempted_accounts: Vec::new(),
                details: Vec::new(),
            });
        });
        self.pending = Some(rx);
        self.pending_storage_format = Some(format);
        self.pending_label = "Converting storage format...".to_string();
        self.set_status("Converting all folders to the new storage format...");
        self.start_poll(cx);
    }

    /// Jump from a folder-pane/status error indicator to the account
    /// settings where the problem can be fixed.
    pub fn open_account_problem(&mut self, account_id: Option<&str>, cx: &mut Context<Self>) {
        self.dismiss_menus();
        self.confirm_delete = false;
        self.show_about = false;
        self.show_key_rotation = false;
        self.show_sync_details = false;
        self.view = AppView::Settings;
        self.settings_section = SettingsSection::Accounts;
        let mut chosen_id: Option<String> = account_id.map(str::to_string);
        if chosen_id.is_none() {
            chosen_id = self.sync_errors.keys().next().cloned();
        }
        if let Some(id) = chosen_id.clone() {
            self.edit_account(&id);
            let state = self
                .profile
                .accounts
                .iter()
                .find(|a| a.id == id)
                .map(|a| rustbird_app::accounts::account_auth_state(&self.profile_dir, a));
            let provider = self
                .profile
                .accounts
                .iter()
                .find(|a| a.id == id)
                .and_then(rustbird_app::thunderbird_creds::account_oauth_provider);
            let error_text = self
                .sync_errors
                .get(&id)
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();
            let auth_issue = matches!(
                state,
                Some(rustbird_app::accounts::AuthState::OAuthRequired)
                    | Some(rustbird_app::accounts::AuthState::PasswordMissing)
                    | Some(rustbird_app::accounts::AuthState::AppPasswordRequired)
            ) || error_text.contains("password")
                || error_text.contains("oauth")
                || error_text.contains("sign-in")
                || error_text.contains("credential")
                || error_text.contains("authentication")
                || error_text.contains("login");
            let email = self
                .profile
                .accounts
                .iter()
                .find(|a| a.id == id)
                .map(|a| a.email.clone())
                .unwrap_or_else(|| id.clone());
            if auth_issue && provider.is_some() {
                self.set_status(format!(
                    "Sign in to fix {} - opening browser sign-in...",
                    email
                ));
                self.start_oauth_signin(cx);
            } else if auth_issue {
                self.focus_request = Some(FieldId::AcctPassword);
                self.set_status(format!(
                    "Enter a password for {} (saved to encrypted .env) and click Test login",
                    email
                ));
            }
        }
        self.blur_fields();
        if self.focus_request.is_some() {
            self.blur_request = false;
        }
        cx.notify();
    }

    /// Explicitly re-import Thunderbird saved sign-ins (passwords + OAuth
    /// refresh tokens), overwriting existing Rustbird credentials.
    pub fn import_thunderbird_credentials(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let dir = self.profile_dir.clone();
        run_async_dialog(
            cx,
            move || {
                let roots = rustbird_core::discover_thunderbird_profile_dirs();
                let mut profile = Profile::load(&dir);
                let report = rustbird_app::thunderbird_creds::import_credentials_from_roots(
                    &dir,
                    &mut profile,
                    &roots,
                    true,
                );
                (profile, report)
            },
            |app, (profile, report), cx| {
                app.profile = profile;
                load_profile_env(&app.profile_dir);
                app.sync_errors.clear();
                app.last_account_test.clear();
                app.refresh_folders();
                app.refresh_messages();
                if report.accounts_updated > 0 {
                    app.set_status(format!(
                        "Imported Thunderbird sign-ins: {} - syncing now",
                        report.summary()
                    ));
                    app.start_sync(cx, false);
                } else {
                    app.set_status(format!("Thunderbird sign-in import: {}", report.summary()));
                }
                cx.notify();
            },
        );
    }

    pub fn retry_failed_accounts(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<String> = self.sync_errors.keys().cloned().collect();
        if ids.is_empty() {
            self.set_status("No failed accounts to retry");
            return;
        }
        self.start_sync_for(Some(ids), cx, false);
    }

    /// Modal listing per-account sync errors and the last sync log lines.
    pub fn sync_details_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let mut body = div().flex().flex_col().gap_2().p_5().child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.fg)
                .child("Sync details"),
        );
        if self.sync_errors.is_empty() {
            body = body.child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child("No per-account sync failures recorded."),
            );
        } else {
            for (acc, err) in &self.sync_errors {
                body = body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .rounded_md()
                        .bg(p.danger_bg)
                        .px(px(10.0))
                        .py(px(7.0))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.danger)
                                .child(acc.clone()),
                        )
                        .child(div().text_xs().text_color(p.danger).child(err.clone())),
                );
            }
        }
        if !self.sync_details.is_empty() {
            body = body.child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.muted)
                    .child("Last sync log"),
            );
            for line in self.sync_details.iter().rev().take(12) {
                body = body.child(div().text_xs().text_color(p.muted).child(line.clone()));
            }
        }
        body = body.child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .pt(px(4.0))
                .child(self.button(
                    "sync-details-retry",
                    "Retry failed accounts",
                    BtnStyle::Primary,
                    !self.sync_errors.is_empty() && self.pending.is_none(),
                    cx,
                    |app, cx| {
                        app.show_sync_details = false;
                        app.retry_failed_accounts(cx);
                    },
                ))
                .child(self.button(
                    "sync-details-close",
                    "Close",
                    BtnStyle::Normal,
                    true,
                    cx,
                    |app, _cx| app.show_sync_details = false,
                )),
        );
        div()
            .id("sync-details-overlay")
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(0.0, 0.0, 0.0, 0.45))
            .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
            .child(
                div()
                    .id("sync-details-card")
                    .w(px(620.0))
                    .max_h(px(480.0))
                    .overflow_y_scroll()
                    .rounded_lg()
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .shadow_2xl()
                    .child(body),
            )
            .into_any_element()
    }

    pub fn poll_pending(&mut self, cx: &mut Context<Self>) -> bool {
        let mut idle_accounts: Vec<String> = Vec::new();
        let mut idle_disconnected = false;
        if let Some(rx) = &self.idle_rx {
            loop {
                match rx.try_recv() {
                    Ok(account) => {
                        if !idle_accounts.contains(&account) {
                            idle_accounts.push(account);
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        idle_disconnected = true;
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                }
            }
        }
        if idle_disconnected {
            self.idle_rx = None;
        }
        if !idle_accounts.is_empty() {
            if self.pending.is_none() {
                self.start_sync_for(Some(idle_accounts), cx, true);
            } else {
                self.idle_pending_accounts.extend(idle_accounts);
            }
            return true;
        }
        let mut startup_hit = None;
        let mut startup_failed = false;
        let startup_held = !self.first_frame_rendered;
        if !startup_held {
            if let Some(rx) = &self.startup_rx {
                match rx.try_recv() {
                    Ok(v) => startup_hit = Some(v),
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => startup_failed = true,
                }
            }
        }
        if startup_failed {
            // The startup worker panicked or failed before sending data:
            // clear the receiver so polling does not spin at 60 Hz forever
            // with the UI stuck on "Loading...".
            self.startup_rx = None;
            if self.status == "Loading..." {
                self.set_status("Ready");
            }
        }
        if let Some(data) = startup_hit {
            self.startup_rx = None;
            let startup_folder = data.folder.clone();
            let startup_placeholder = self.selected_folder == FOLDER_INBOX
                || self.selected_folder.is_empty()
                || !self.folder_is_available(&self.selected_folder);
            let folder_ok = self.selected_search.is_none()
                && self.search.trim().is_empty()
                && !startup_folder.is_empty()
                && (startup_folder == self.selected_folder || startup_placeholder);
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
                self.selected_folder = startup_folder.clone();
                self.sync_selected_account_for(&startup_folder);
                self.apply_metas_deferred(metas, cx);
            } else if self.selected_search.is_some() {
                self.refresh_messages();
            } else if !self.folder_is_available(&self.selected_folder) {
                if self.folder_is_available(&startup_folder) {
                    self.selected_folder = startup_folder.clone();
                    self.sync_selected_account_for(&startup_folder);
                    self.apply_metas_deferred(metas, cx);
                } else {
                    if let Some(f) = self.default_folder() {
                        self.selected_folder = f;
                    }
                    self.sync_selected_account_for(&self.selected_folder.clone());
                    self.refresh_messages();
                }
            }
            if self.selected_id.is_none() {
                if let Some(saved_id) = self.settings.selected_message_id.clone() {
                    if self.metas.iter().any(|m| m.id == saved_id) {
                        self.selected_id = Some(saved_id);
                        self.load_selected(false);
                        let y = self.settings.reading_scroll_y;
                        if y != 0.0 {
                            self.reading_scroll.set_offset(point(px(0.0), px(y)));
                        }
                    }
                }
            }
            if data.migration.messages > 0 {
                self.set_status(format!(
                    "Migrated {} message(s) from {} Thunderbird folder(s)",
                    data.migration.messages,
                    data.migration.folders.len()
                ));
            } else if let Some(notice) = self.startup_notice.take() {
                self.set_status(format!("{} · Ready", notice));
            } else if self.status == "Loading..." {
                self.set_status("Ready");
            }
            if !self.quick_filter.trim().is_empty() {
                self.start_quick_filter_search(cx);
            }
            // Build/refresh the persistent search index in the background
            // after the first screen is usable; searches use it incrementally.
            self.kick_gloda_reconcile();
            return true;
        }
        let mut quick_hit = None;
        if let Some(rx) = &self.quick_rx {
            match rx.try_recv() {
                Ok(v) => quick_hit = Some(v),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.quick_rx = None;
                    self.quick_loading = false;
                    return true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some((gen, key, ids)) = quick_hit {
            self.quick_rx = None;
            self.quick_loading = false;
            if gen == self.quick_gen && key == self.quick_content_key {
                self.quick_content_ids = ids;
                self.quick_content_rev = self.quick_content_rev.wrapping_add(1);
            }
            return true;
        }
        let mut search_hit = None;
        if let Some(rx) = &self.search_rx {
            match rx.try_recv() {
                Ok(v) => search_hit = Some(v),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.search_rx = None;
                    self.loading_list = false;
                    return true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some((gen, metas, truncated)) = search_hit {
            self.search_rx = None;
            self.loading_list = false;
            if gen == self.search_gen {
                if truncated && !metas.is_empty() {
                    self.set_status(format!(
                        "Showing the first {} matches - refine the search to narrow it",
                        metas.len()
                    ));
                } else if self.status.starts_with("Searching") {
                    if metas.is_empty() {
                        self.set_status("No matches");
                    } else {
                        self.set_status(format!("{} match(es)", metas.len()));
                    }
                }
                self.apply_metas_deferred(metas, cx);
                if !self.quick_filter.trim().is_empty() {
                    self.start_quick_filter_search(cx);
                }
            }
            return true;
        }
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
                    Ok(mut m) => {
                        if self.settings.mark_read_on_open && m.flags.is_unread() {
                            let f = m.folder.clone();
                            let mid = m.id.clone();
                            if self.store.toggle_flags(&f, &mid, Flags::SEEN).is_ok() {
                                m.flags.insert(Flags::SEEN);
                                if let Some(info) = self.folders.iter_mut().find(|fi| fi.name == f) {
                                    info.unread = info.unread.saturating_sub(1);
                                }
                                for meta in self.metas.iter_mut() {
                                    if meta.id == mid {
                                        meta.flags.insert(Flags::SEEN);
                                    }
                                }
                                self.metas_rev = self.metas_rev.wrapping_add(1);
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
                        self.prefetch_around_selection();
                    }
                    Err(e) => {
                        self.set_status(format!("Cannot read message: {}", e));
                        self.message = None;
                    }
                }
            }
            return true;
        }
        if let Some(rx) = &self.key_scope_rx {
            match rx.try_recv() {
                Ok(scope) => {
                    self.key_scope = Some(scope);
                    self.key_scope_rx = None;
                    self.set_status("Review the key rotation scope, then choose an action.");
                    return true;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.key_scope = Some(EncryptionScope::default());
                    self.key_scope_rx = None;
                    return true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        let Some(rx) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Ok(res) => {
                self.pending = None;
                self.pending_label.clear();
                self.rotation_progress = None;
                if !res.attempted_accounts.is_empty() || !res.details.is_empty() {
                    for acc in &res.attempted_accounts {
                        self.sync_errors.remove(acc);
                        self.last_account_test.remove(acc);
                    }
                    for (acc, err) in &res.sync_errors {
                        self.sync_errors.insert(acc.clone(), err.clone());
                        self.last_account_test
                            .insert(acc.clone(), format!("Sync failed: {}", err));
                    }
                    if !res.details.is_empty() {
                        self.sync_details = res.details.clone();
                    }
                }
                let is_ok = res.text.starts_with("OK:");
                if let Some(rest) = res.text.strip_prefix("OK:") {
                    if let Some(fmt) = self.pending_storage_format.take() {
                        self.settings.storage_format = fmt;
                        self.save_settings();
                    }
                    self.set_status(rest.trim().to_string());
                    if !res.attempted_accounts.is_empty() {
                        self.profile = Profile::load(&self.profile_dir);
                        self.refresh_folders();
                        self.refresh_messages();
                        self.kick_gloda_reconcile();
                    }
                } else {
                    self.pending_storage_format = None;
                    if !res.attempted_accounts.is_empty() {
                        // A failed sync may have refreshed credentials from
                        // Thunderbird; pick up the saved account config.
                        self.profile = Profile::load(&self.profile_dir);
                        load_profile_env(&self.profile_dir);
                    }
                    let raw = res.text.strip_prefix("ERR:").unwrap_or(&res.text);
                    let err = raw.split(" ERR:").last().unwrap_or(raw).trim().to_string();
                    self.set_status(format!("Failed: {}", err));
                }
                if is_ok
                    && res.notify
                    && self.settings.notifications_enabled
                    && !res.new_mail.is_empty()
                {
                    let total: usize = res.new_mail.iter().map(|(_, n)| *n).sum();
                    let title = if total == 1 {
                        "New message".to_string()
                    } else {
                        format!("{} new messages", total)
                    };
                    let single = res.new_mail.len() == 1;
                    let parts: Vec<String> = res
                        .new_mail
                        .iter()
                        .map(|(id, n)| {
                            let name = self
                                .profile
                                .accounts
                                .iter()
                                .find(|a| &a.id == id)
                                .map(|a| a.name.clone())
                                .filter(|n| !n.trim().is_empty())
                                .unwrap_or_else(|| id.clone());
                            if single {
                                if *n == 1 {
                                    format!("1 new message in {}", name)
                                } else {
                                    format!("{} new messages in {}", n, name)
                                }
                            } else {
                                format!("{}: {}", name, n)
                            }
                        })
                        .collect();
                    self.notify_desktop(cx, "rustbird-mail", &title, &parts.join(", "));
                }
                if is_ok {
                    if let Some(account_id) = res.sync_account {
                        self.start_sync_for(Some(vec![account_id]), cx, false);
                    }
                }
                if self.pending.is_none() && !self.idle_pending_accounts.is_empty() {
                    let queued: Vec<String> = self.idle_pending_accounts.drain().collect();
                    self.start_sync_for(Some(queued), cx, true);
                }
                true
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                self.pending_label.clear();
                self.pending_storage_format = None;
                self.rotation_progress = None;
                true
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => false,
        }
    }

    /// Post a native desktop notification when enabled, with optional sound.
    pub fn notify_desktop(&self, cx: &mut Context<Self>, tag: &str, title: &str, body: &str) {
        if !self.settings.notifications_enabled {
            return;
        }
        show_desktop_notification(cx, tag, title, body, self.settings.notification_sound);
    }

    #[cfg(target_os = "windows")]
    pub fn start_tray_poll(&mut self, cx: &mut Context<Self>) {
        let Some(rx) = tray::take_receiver() else {
            return;
        };
        self.tray_available = true;
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            let mut events = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
            if events.is_empty() {
                continue;
            }
            let alive = this
                .update(cx, |app, cx| {
                    for ev in events {
                        match ev {
                            tray::TrayEvent::Show => app.show_from_tray(cx),
                            tray::TrayEvent::Quit => cx.quit(),
                        }
                    }
                })
                .is_ok();
            if !alive {
                break;
            }
        })
        .detach();
    }

    #[cfg(not(target_os = "windows"))]
    pub fn start_tray_poll(&mut self, _cx: &mut Context<Self>) {}

    pub fn show_from_tray(&mut self, cx: &mut Context<Self>) {
        self.tray_hidden = false;
        if let Some(hwnd) = self.main_hwnd {
            tray::show_window(hwnd);
        }
        cx.activate(true);
        cx.notify();
    }

    /// Returns true when the close request was vetoed and the window was
    /// hidden in the notification area instead of closing.
    pub fn handle_close_requested(&mut self, cx: &mut Context<Self>) -> bool {
        if self.settings.minimize_to_tray && self.tray_available {
            if let Some(hwnd) = self.main_hwnd {
                tray::hide_window(hwnd);
                self.tray_hidden = true;
                cx.notify();
                return true;
            }
        }
        false
    }

    pub fn handle_window_hidden(&mut self, cx: &mut Context<Self>) {
        if self.settings.minimize_to_tray && self.tray_available && !self.tray_hidden {
            if let Some(hwnd) = self.main_hwnd {
                if tray::window_is_minimized(hwnd) {
                    tray::hide_window(hwnd);
                    self.tray_hidden = true;
                    cx.notify();
                }
            }
        }
    }

    pub fn start_poll(&mut self, cx: &mut Context<Self>) {
        if self.poll_active {
            return;
        }
        self.poll_active = true;
        cx.spawn(async move |this, cx| {
            let mut wait = Duration::from_millis(4);
            loop {
                cx.background_executor().timer(wait).await;
                let (done, fast) = this
                    .update(cx, |app, cx| {
                        if app.poll_pending(cx) {
                            cx.notify();
                        }
                        let done = app.pending.is_none()
                            && app.search_rx.is_none()
                            && app.quick_rx.is_none()
                            && app.startup_rx.is_none()
                            && app.idle_rx.is_none()
                            && app.message_rx.is_none()
                            && app.key_scope_rx.is_none();
                        if done {
                            app.poll_active = false;
                        }
                        let fast = app.pending.is_some()
                            || app.search_rx.is_some()
                            || app.quick_rx.is_some()
                            || app.startup_rx.is_some()
                            || app.message_rx.is_some()
                            || app.key_scope_rx.is_some();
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

    pub fn dismiss_menus(&mut self) {
        self.context_menu = None;
        self.folder_menu = None;
        self.reading_menu = None;
    }

    pub fn open_message_menu_at(&mut self, x: f32, y: f32) {
        self.dismiss_menus();
        self.context_menu = Some((x, y));
    }

    pub fn open_folder_menu_at(&mut self, x: f32, y: f32, name: String) {
        self.dismiss_menus();
        self.folder_menu = Some(FolderMenuState { x, y, name });
    }

    pub fn open_reading_menu_at(&mut self, x: f32, y: f32, target: ReadingMenuTarget) {
        self.dismiss_menus();
        self.reading_menu = Some(ReadingMenuState { x, y, target });
    }

    pub fn has_blocking_overlay(&self) -> bool {
        self.pdf_editor.is_some()
            || self.confirm_delete
            || self.folder_delete_target.is_some()
            || self.backup_key_popup.is_some()
            || self.backup_import_pending.is_some()
            || self.backup_rekey_path.is_some()
            || self.show_move_menu
            || self.show_about
            || self.show_event_editor
            || self.show_key_rotation
            || self.show_sync_details
    }

    pub fn switch_view(&mut self, view: AppView) {
        if self.has_blocking_overlay() {
            return;
        }
        self.dismiss_menus();
        if view == AppView::Calendar && self.view != AppView::Calendar {
            self.reload_calendars();
            self.cal_scroll_pending.set(true);
        }
        self.view = view;
        self.blur_fields();
    }

    // ------------------------------------------------------------ inputs
    pub fn field_text(&self, field: FieldId) -> &str {
        match field {
            FieldId::Search => &self.search,
            FieldId::QuickFilter => &self.quick_filter,
            FieldId::AddrSearch => &self.addr_search,
            FieldId::ContactName => &self.contact_name,
            FieldId::ContactEmail => &self.contact_email,
            FieldId::ContactPhone => &self.contact_phone,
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
            FieldId::AcctName => &self.account_form.name,
            FieldId::AcctEmail => &self.account_form.email,
            FieldId::AcctSignature => &self.account_form.signature,
            FieldId::ImapHost => &self.account_form.imap_host,
            FieldId::ImapUser => &self.account_form.imap_user,
            FieldId::SmtpHost => &self.account_form.smtp_host,
            FieldId::SmtpUser => &self.account_form.smtp_user,
            FieldId::PasswordEnv => &self.account_form.password_env,
            FieldId::AcctPassword => &self.account_form.password,
            FieldId::OauthClientId => &self.account_form.oauth_client_id,
            FieldId::OauthSecretEnv => &self.account_form.oauth_secret_env,
            FieldId::ExcludeFolders => &self.account_form.exclude_folders,
            FieldId::PdfSigText => &self.pdf_sig_text,
            FieldId::PdfText => &self.pdf_text,
            FieldId::NewFolder => &self.new_folder_name,
            FieldId::BackupKey => &self.backup_key,
            _ => "",
        }
    }

    pub fn field_text_mut(&mut self, field: FieldId) -> &mut String {
        match field {
            FieldId::Search => &mut self.search,
            FieldId::QuickFilter => &mut self.quick_filter,
            FieldId::AddrSearch => &mut self.addr_search,
            FieldId::ContactName => &mut self.contact_name,
            FieldId::ContactEmail => &mut self.contact_email,
            FieldId::ContactPhone => &mut self.contact_phone,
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
            FieldId::AcctName => &mut self.account_form.name,
            FieldId::AcctEmail => &mut self.account_form.email,
            FieldId::AcctSignature => &mut self.account_form.signature,
            FieldId::ImapHost => &mut self.account_form.imap_host,
            FieldId::ImapUser => &mut self.account_form.imap_user,
            FieldId::SmtpHost => &mut self.account_form.smtp_host,
            FieldId::SmtpUser => &mut self.account_form.smtp_user,
            FieldId::PasswordEnv => &mut self.account_form.password_env,
            FieldId::AcctPassword => &mut self.account_form.password,
            FieldId::OauthClientId => &mut self.account_form.oauth_client_id,
            FieldId::OauthSecretEnv => &mut self.account_form.oauth_secret_env,
            FieldId::ExcludeFolders => &mut self.account_form.exclude_folders,
            FieldId::PdfSigText => &mut self.pdf_sig_text,
            FieldId::PdfText => &mut self.pdf_text,
            FieldId::NewFolder => &mut self.new_folder_name,
            FieldId::BackupKey => &mut self.backup_key,
            _ => &mut self.search,
        }
    }

    pub fn init_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.main_hwnd = tray::window_hwnd(window);
        tray::remember_main_window(self.main_hwnd);
        let close_entity = cx.weak_entity();
        window.on_window_should_close(cx, move |_window, cx| {
            let hidden = close_entity
                .update(cx, |app, cx| app.handle_close_requested(cx))
                .unwrap_or(false);
            !hidden
        });
        let vis_entity = cx.weak_entity();
        let visibility_sub = window.observe_window_visibility(move |visibility, _window, cx| {
            let _ = vis_entity.update(cx, |app, cx| match visibility {
                gpui::WindowVisibility::Hidden => app.handle_window_hidden(cx),
                gpui::WindowVisibility::Visible => app.tray_hidden = false,
            });
        });
        self._input_subs.push(visibility_sub);
        const MAIN_FIELDS: [FieldId; 34] = [
            FieldId::Search,
            FieldId::QuickFilter,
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
            FieldId::ExcludeFolders,
            FieldId::PdfSigText,
            FieldId::PdfText,
            FieldId::NewFolder,
            FieldId::BackupKey,
            FieldId::ComposeTo,
            FieldId::ComposeSubject,
        ];
        for field in MAIN_FIELDS {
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
    }

    pub fn store_field(&mut self, field: FieldId, text: String, cx: &mut Context<Self>) {
        if self.field_text(field) == text {
            return;
        }
        *self.field_text_mut(field) = text;
        self.after_field_edit(field, cx);
    }

    pub fn field_enter(&mut self, field: FieldId, _secondary: bool, cx: &mut Context<Self>) {
        if field == FieldId::NewFolder {
            self.create_folder_from_input();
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
        } else if field == FieldId::Search {
            self.cancel_search();
            self.search_gen += 1;
            let gen = self.search_gen;
            self.search_rx = None;
            self.search_cancel = Some(Arc::new(AtomicBool::new(false)));
            self.selected_id = None;
            self.message = None;
            self.reading_cache = None;
            if self.search.trim().is_empty() {
                self.set_status("Ready");
                self.reload_visible_async(cx, false);
            } else {
                self.metas.clear();
                self.loading_list = true;
                self.set_status("Searching all accounts...");
                self.dispatch_search(gen, cx);
            }
        } else if field == FieldId::QuickFilter {
            self.start_quick_filter_search(cx);
        } else if field == FieldId::BackupKey {
            self.submit_backup_key(cx);
        }
        cx.notify();
    }

    pub fn after_field_edit(&mut self, field: FieldId, cx: &mut Context<Self>) {
        if field == FieldId::QuickFilter {
            self.start_quick_filter_search(cx);
            return;
        }
        if field == FieldId::Search {
            self.cancel_search();
            self.search_gen += 1;
            let gen = self.search_gen;
            self.search_rx = None;
            self.search_cancel = Some(Arc::new(AtomicBool::new(false)));
            self.selected_id = None;
            self.message = None;
            self.reading_cache = None;
            self.quick_content_key.clear();
            self.quick_content_ids.clear();
            self.quick_content_rev = self.quick_content_rev.wrapping_add(1);
            if self.search.trim().is_empty() {
                self.set_status("Ready");
                self.reload_visible_async(cx, false);
                return;
            }
            // Show the animated search placeholder immediately; keep the old
            // rows off screen while the new query scans every account.
            self.metas.clear();
            self.loading_list = true;
            self.set_status("Searching all accounts...");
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

    /// Folders backing the currently displayed message list (accounts'
    /// folders for global/all-accounts views, or one folder).
    pub fn current_list_sources(&self) -> Vec<String> {
        if let Some(s) = self.active_saved_search() {
            return match &s.folder {
                Some(f) => self.source_folders_for(f),
                None => self.store.list_folders().unwrap_or_default(),
            };
        }
        if !self.search.trim().is_empty() {
            return self.store.list_folders().unwrap_or_default();
        }
        self.source_folders_for(&self.selected_folder)
    }

    /// Reload the current folder / saved-search list off the UI thread.
    /// Used when clearing the global search so returning to a huge folder
    /// never freezes the click or the clear button.
    pub fn reload_visible_async(&mut self, cx: &mut Context<Self>, show_loading: bool) {
        self.cancel_search();
        self.search_gen += 1;
        let gen = self.search_gen;
        self.search_rx = None;
        if show_loading {
            self.metas.clear();
            self.loading_list = true;
        }
        self.quick_content_key.clear();
        self.quick_content_ids.clear();
        self.quick_content_rev = self.quick_content_rev.wrapping_add(1);
        let store = self.store.clone();
        let saved = self.active_saved_search().cloned();
        let saved_sources = saved
            .as_ref()
            .and_then(|s| s.folder.as_ref())
            .filter(|f| is_all_accounts_folder(f))
            .map(|f| self.source_folders_for(f));
        let selected_folder = self.selected_folder.clone();
        let sources = self.source_folders_for(&selected_folder);
        let query_text = self.search.clone();
        let (tx, rx) = channel();
        self.search_rx = Some(rx);
        thread::spawn(move || {
            let metas = if let Some(s) = &saved {
                let mut q = SearchQuery::parse(&s.query);
                if !query_text.trim().is_empty() {
                    q.terms.extend(SearchQuery::parse(&query_text).terms);
                }
                match &s.folder {
                    Some(_) if saved_sources.is_some() => {
                        search_source_folders(&store, saved_sources.as_deref().unwrap_or(&[]), &q)
                    }
                    Some(f) => store.search_folder(f, &q).unwrap_or_default(),
                    None => store.search_all(&q).unwrap_or_default(),
                }
            } else if query_text.trim().is_empty() {
                list_source_folders(&store, &sources)
            } else {
                store
                    .search_all(&SearchQuery::parse(&query_text))
                    .unwrap_or_default()
            };
            let _ = tx.send((gen, metas, false));
        });
        self.start_poll(cx);
        if !self.quick_filter.trim().is_empty() {
            self.start_quick_filter_search(cx);
        }
    }

    /// Content-aware quick filter lookup (async, cancellable). Header
    /// matches are applied immediately by `visible_rows`; body/content
    /// matches arrive here and are ranked below subject/title matches.
    pub fn start_quick_filter_search(&mut self, cx: &mut Context<Self>) {
        if let Some(c) = self.quick_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.quick_gen += 1;
        let gen = self.quick_gen;
        self.quick_rx = None;
        let q = self.quick_filter.trim().to_ascii_lowercase();
        if q.is_empty() {
            self.quick_content_key.clear();
            self.quick_content_ids.clear();
            self.quick_content_rev = self.quick_content_rev.wrapping_add(1);
            self.quick_loading = false;
            return;
        }
        let key = format!(
            "{}\u{0}{}\u{0}{}",
            self.selected_folder,
            self.selected_search.as_deref().unwrap_or(""),
            q
        );
        self.quick_content_key = key.clone();
        self.quick_content_ids.clear();
        self.quick_content_rev = self.quick_content_rev.wrapping_add(1);
        self.quick_loading = true;
        let cancel = Arc::new(AtomicBool::new(false));
        self.quick_cancel = Some(cancel.clone());
        let store = self.store.clone();
        let sources = self.current_list_sources();
        let gate = self.search_gate.clone();
        let (tx, rx) = channel();
        self.quick_rx = Some(rx);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(8))
                .await;
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            thread::spawn(move || {
                let _guard = gate.lock().unwrap_or_else(|p| p.into_inner());
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let mut ids = HashSet::new();
                for src in &sources {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    // Fast path: scan the warmed in-memory plain-text body
                    // index (no SQLite decrypt pass per keystroke). Fall back
                    // to the exact folder scan while the index is warming.
                    match store.search_text_ids_cancellable(src, &q, &cancel) {
                        Ok(Some(found)) => {
                            ids.extend(found);
                        }
                        _ => {
                            let query = SearchQuery {
                                terms: vec![SearchTerm::Text(q.clone())],
                            };
                            if let Ok(metas) = store.search_folder_cancellable(src, &query, &cancel)
                            {
                                for m in metas {
                                    ids.insert(m.id);
                                }
                            }
                        }
                    }
                }
                let _ = tx.send((gen, key, ids));
            });
            let _ = this.update(cx, |app, cx| app.start_poll(cx));
        })
        .detach();
    }

    pub fn kick_gloda_reconcile(&self) {
        if self.gloda_reconciling.swap(true, Ordering::SeqCst) {
            return;
        }
        let store = self.store.clone();
        let flag = self.gloda_reconciling.clone();
        let sources = self.current_list_sources();
        thread::spawn(move || {
            let _ = store.reconcile_gloda();
            // Warm the quick-filter body index after the index is fresh so
            // typing in the filter never has to decrypt thousands of bodies.
            for src in &sources {
                let _ = store.prewarm_search_text_index(src);
            }
            flag.store(false, Ordering::SeqCst);
        });
    }

    /// Signal any in-flight interactive search to stop as soon as it can.
    pub fn cancel_search(&mut self) {
        if let Some(c) = self.search_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
    }

    pub fn dispatch_search(&mut self, gen: u64, cx: &mut Context<Self>) {
        const SEARCH_RESULT_CAP: usize = 2000;
        let store = self.store.clone();
        let query = self.search.clone();
        let saved = self.active_saved_search().cloned();
        let saved_sources = saved
            .as_ref()
            .and_then(|s| s.folder.as_ref())
            .filter(|f| is_all_accounts_folder(f))
            .map(|f| self.source_folders_for(f));
        let cancel = self
            .search_cancel
            .get_or_insert_with(|| Arc::new(AtomicBool::new(false)))
            .clone();
        let gate = self.search_gate.clone();
        let (tx, rx) = channel();
        self.search_rx = Some(rx);
        self.loading_list = true;
        thread::spawn(move || {
            // Only one heavy scan at a time, so rapid typing never piles up
            // concurrent full-store scans or runs memory out on huge folders.
            let _guard = gate.lock().unwrap_or_else(|p| p.into_inner());
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let mut q = SearchQuery::parse(&query);
            let mut truncated = false;
            let metas = if let Some(s) = &saved {
                q.terms.extend(SearchQuery::parse(&s.query).terms);
                match &s.folder {
                    Some(_) if saved_sources.is_some() => {
                        let (m, t) = search_source_folders_cancellable(
                            &store,
                            saved_sources.as_deref().unwrap_or(&[]),
                            &q,
                            SEARCH_RESULT_CAP,
                            &cancel,
                        );
                        truncated = t;
                        m
                    }
                    Some(f) => match store.search_folder_cancellable(f, &q, &cancel) {
                        Ok(mut m) => {
                            if m.len() > SEARCH_RESULT_CAP {
                                truncated = true;
                                m.truncate(SEARCH_RESULT_CAP);
                            }
                            m
                        }
                        Err(_) => Vec::new(),
                    },
                    None => match store.search_all_cancellable(&q, SEARCH_RESULT_CAP, &cancel) {
                        Ok((m, t)) => {
                            truncated = t;
                            m
                        }
                        Err(_) => Vec::new(),
                    },
                }
            } else {
                match store.search_all_cancellable(&q, SEARCH_RESULT_CAP, &cancel) {
                    Ok((m, t)) => {
                        truncated = t;
                        m
                    }
                    Err(_) => Vec::new(),
                }
            };
            let _ = tx.send((gen, metas, truncated));
        });
        self.start_poll(cx);
    }

    pub fn sync_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (field, state) in &self.inputs {
            let want = self.field_text(*field);
            if state.read(cx).value().as_ref() != want {
                let want = want.to_string();
                state.update(cx, |s, cx| s.set_value(want, window, cx));
            }
        }
        if self.blur_request {
            self.blur_request = false;
            if self.focused_field(window, cx).is_some() {
                window.focus(&self.focus_handle, cx);
            }
        }
        if let Some(field) = self.focus_request.take() {
            if let Some(state) = self.inputs.get(&field) {
                state.update(cx, |s, cx| s.focus(window, cx));
            }
        }
        if window.focused(cx).is_none() {
            window.focus(&self.focus_handle, cx);
        }
        self.active_field = self.focused_field(window, cx);
    }

    pub fn focused_field(&self, window: &Window, cx: &App) -> Option<FieldId> {
        self.inputs
            .iter()
            .find(|(_, s)| s.read(cx).focus_handle(cx).is_focused(window))
            .map(|(f, _)| *f)
    }

    pub fn blur_fields(&mut self) {
        self.active_field = None;
        self.blur_request = true;
    }

    pub fn handle_root_key(
        &mut self,
        ev: &KeyDownEvent,
        focused_input: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &ev.keystroke;
        let key = ks.key.as_str();
        let mods = ks.modifiers;
        let cmd = mods.control || mods.platform || mods.secondary(cx);
        if cmd && key == "," {
            self.switch_view(AppView::Settings);
            cx.notify();
            return;
        }
        if cmd && key == "q" {
            cx.quit();
            return;
        }
        if cmd && !focused_input && key == "c" {
            let text = gpui_base::TextSelection::selected_text(window, cx)
                .trim()
                .to_string();
            if !text.is_empty() {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            }
            return;
        }
        if cmd && !focused_input {
            match key {
                "a" if self.view == AppView::Mail => {
                    let ids = self.visible_message_ids();
                    self.multi_selected = ids.iter().cloned().collect();
                    self.selection_anchor = ids.first().cloned();
                    if let Some(first) = ids.first() {
                        if self.selected_id.is_none() {
                            self.selected_id = Some(first.clone());
                            self.load_selected_async(cx);
                        }
                    }
                    if !ids.is_empty() {
                        self.set_status(format!("{} message(s) selected", ids.len()));
                    }
                    cx.notify();
                    return;
                }
                "1" => {
                    self.switch_view(AppView::Mail);
                    cx.notify();
                    return;
                }
                "2" => {
                    self.switch_view(AppView::AddressBook);
                    cx.notify();
                    return;
                }
                "3" => {
                    self.switch_view(AppView::Calendar);
                    cx.notify();
                    return;
                }
                "4" => {
                    self.switch_view(AppView::Tasks);
                    cx.notify();
                    return;
                }
                "5" => {
                    self.switch_view(AppView::Settings);
                    cx.notify();
                    return;
                }
                "r" if self.view == AppView::Mail => {
                    self.compose_reply(mods.shift, cx);
                    cx.notify();
                    return;
                }
                "l" if self.view == AppView::Mail => {
                    self.compose_forward(cx);
                    cx.notify();
                    return;
                }
                "j" if self.view == AppView::Mail => {
                    if mods.shift {
                        self.move_back_to_inbox();
                    } else {
                        self.act_selected("junk", cx);
                    }
                    cx.notify();
                    return;
                }
                "z" if self.view == AppView::Mail && !mods.shift => {
                    self.undo_last(cx);
                    cx.notify();
                    return;
                }
                _ => {}
            }
        }
        if key == "escape" {
            if let Some(ed) = self.pdf_editor.as_mut() {
                if self.pdf_resize.is_some() || ed.drag.is_some() {
                    self.pdf_resize = None;
                    ed.drag = None;
                    cx.notify();
                    return;
                }
                if ed.drawing {
                    ed.drawing = false;
                    cx.notify();
                    return;
                }
                if ed.signing {
                    if ed.selected_sig.is_some()
                        || ed.stamp_preview.is_some()
                        || ed.sig_png.is_some()
                    {
                        ed.selected_sig = None;
                        ed.stamp_preview = None;
                        ed.sig_png = None;
                        ed.sig_dims = None;
                        ed.drag = None;
                        cx.notify();
                        return;
                    }
                    ed.signing = false;
                    ed.drawing = false;
                    ed.drag = None;
                    cx.notify();
                    return;
                }
                self.close_overlays();
                cx.notify();
                return;
            }
            if self.context_menu.is_some()
                || self.folder_menu.is_some()
                || self.reading_menu.is_some()
            {
                self.dismiss_menus();
                cx.notify();
                return;
            }
            if self.show_new_folder || self.folder_rename_target.is_some() {
                self.show_new_folder = false;
                self.folder_rename_target = None;
                self.new_folder_name.clear();
                self.blur_fields();
                cx.notify();
                return;
            }
            if self.has_blocking_overlay() {
                self.close_overlays();
                cx.notify();
            } else if focused_input {
                self.blur_fields();
                cx.notify();
            }
            return;
        }
        if self.context_menu.is_some() || self.folder_menu.is_some() || self.reading_menu.is_some()
        {
            self.dismiss_menus();
            cx.notify();
        }
        if focused_input {
            return;
        }
        if let Some(ed) = self.pdf_editor.as_mut() {
            if ed.signing && ed.sig_png.is_some() && ed.stamp_preview.is_some() {
                let step = if mods.shift { 0.02 } else { 0.005 };
                let [u0, v0, u1, v1] = ed.placement;
                let du = u1 - u0;
                let dv = v1 - v0;
                let next = match key {
                    "left" => Some([
                        (u0 - step).clamp(0.0, (1.0 - du).max(0.0)),
                        v0,
                        (u0 - step).clamp(0.0, (1.0 - du).max(0.0)) + du,
                        v1,
                    ]),
                    "right" => Some([
                        (u0 + step).clamp(0.0, (1.0 - du).max(0.0)),
                        v0,
                        (u0 + step).clamp(0.0, (1.0 - du).max(0.0)) + du,
                        v1,
                    ]),
                    "up" => Some([
                        u0,
                        (v0 - step).clamp(0.0, (1.0 - dv).max(0.0)),
                        u1,
                        (v0 - step).clamp(0.0, (1.0 - dv).max(0.0)) + dv,
                    ]),
                    "down" => Some([
                        u0,
                        (v0 + step).clamp(0.0, (1.0 - dv).max(0.0)),
                        u1,
                        (v0 + step).clamp(0.0, (1.0 - dv).max(0.0)) + dv,
                    ]),
                    _ => None,
                };
                if let Some(next) = next {
                    ed.placement = next;
                    cx.notify();
                    return;
                }
                if matches!(key, "delete" | "backspace") {
                    ed.selected_sig = None;
                    ed.stamp_preview = None;
                    ed.sig_png = None;
                    ed.sig_dims = None;
                    ed.drag = None;
                    cx.notify();
                    return;
                }
            }
        }
        match self.view {
            AppView::Mail => match key {
                "delete" | "backspace" => {
                    if self.settings.confirm_delete && self.selected_id.is_some() {
                        self.confirm_delete = true;
                    } else {
                        self.act_selected("delete", cx);
                    }
                    cx.notify();
                }
                "up" => {
                    self.select_adjacent(-1, cx);
                    cx.notify();
                }
                "down" => {
                    self.select_adjacent(1, cx);
                    cx.notify();
                }
                "home" => {
                    self.select_adjacent(i32::MIN / 2, cx);
                    cx.notify();
                }
                "end" => {
                    self.select_adjacent(i32::MAX / 2, cx);
                    cx.notify();
                }
                "n" => {
                    self.compose_new(cx);
                    cx.notify();
                }
                "r" if mods.shift => {
                    self.compose_reply(true, cx);
                    cx.notify();
                }
                "r" => {
                    self.compose_reply(false, cx);
                    cx.notify();
                }
                "f" => {
                    self.compose_forward(cx);
                    cx.notify();
                }
                "j" if mods.shift => {
                    self.move_back_to_inbox();
                    cx.notify();
                }
                "j" => {
                    self.act_selected("junk", cx);
                    cx.notify();
                }
                "a" => {
                    self.act_selected("archive", cx);
                    cx.notify();
                }
                "m" => {
                    self.act_selected("read", cx);
                    cx.notify();
                }
                "s" => {
                    self.act_selected("flag", cx);
                    cx.notify();
                }
                _ => {}
            },
            AppView::Calendar => {
                if self.cal_handle_key(key) {
                    cx.notify();
                }
            }
            _ => {}
        }
        let _ = window;
    }

    // ------------------------------------------------------ PDF signer
    /// Open the in-app PDF signature editor for a PDF attachment of the
    /// currently displayed message.
    pub fn open_pdf_editor(&mut self, att_idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_menus();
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
        let pages = match pdf::render_pages(&bytes, &preview_dir, 1400.0) {
            Ok(p) => p,
            Err(e) => {
                self.set_status(format!("Cannot open PDF: {e}"));
                cx.notify();
                return;
            }
        };
        let ed = PdfEditorState {
            attachment_idx: att_idx,
            filename,
            pdf_bytes: bytes,
            pages,
            page_idx: 0,
            preview_dir,
            signing: false,
            zoom: 1.0,
            view_w: (window.viewport_size().width.as_f32() - 96.0).clamp(760.0, 1400.0),
            view_h: (window.viewport_size().height.as_f32() - 120.0).clamp(480.0, 900.0),
            selected_sig: None,
            stamp_preview: None,
            sig_png: None,
            sig_dims: None,
            placement: [0.58, 0.72, 0.90, 0.84],
            mode: PdfSigMode::Type,
            draw_strokes: Vec::new(),
            drawing: false,
            draw_bounds: Rc::new(Cell::new(Bounds::default())),
            drag: None,
            error: String::new(),
        };
        self.pdf_editor = Some(ed);
        self.blur_fields();
        cx.notify();
    }

    fn select_pdf_signature(&mut self, id: &str) {
        let Some(sig) = self.signatures.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        let path = signature::signature_path(&self.profile_dir, &sig);
        let png = match rustbird_core::secure::read_profile_bytes(&self.profile_dir, &path) {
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
            ed.stamp_preview = Some(path);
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

    fn pdf_upload_signature(&mut self, cx: &mut Context<Self>) {
        run_async_dialog(
            cx,
            || {
                let path = rfd::FileDialog::new()
                    .add_filter("Images", &["png", "jpg", "jpeg"])
                    .pick_file()?;
                let name = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "Uploaded signature".to_string());
                Some((name, signature::import_signature_image(&path)))
            },
            |app, picked, _cx| {
                let Some((name, result)) = picked else {
                    return;
                };
                match result {
                    Ok(png) => app.pdf_add_signature_png(&name, png),
                    Err(e) => {
                        if let Some(ed) = app.pdf_editor.as_mut() {
                            ed.error = e;
                        }
                    }
                }
            },
        );
    }

    fn pdf_import_thunderbird_signatures(&mut self, cx: &mut Context<Self>) {
        let profile_dir = self.profile_dir.clone();
        run_async_dialog(
            cx,
            move || {
                let roots = discover_thunderbird_profile_dirs();
                let mut added =
                    signature::import_thunderbird_signatures_from_roots(&profile_dir, &roots);
                if added == 0 {
                    let dir = rfd::FileDialog::new()
                        .set_title("Choose a Thunderbird profile folder")
                        .pick_folder()?;
                    let mut roots = vec![dir.clone()];
                    if let Ok(rd) = std::fs::read_dir(&dir) {
                        for entry in rd.flatten() {
                            let p = entry.path();
                            if p.is_dir() {
                                roots.push(p);
                            }
                        }
                    }
                    added +=
                        signature::import_thunderbird_signatures_from_roots(&profile_dir, &roots);
                }
                Some(added)
            },
            |app, result, _cx| {
                let Some(added) = result else {
                    return;
                };
                app.signatures = signature::load_signatures(&app.profile_dir);
                if added > 0 {
                    app.set_status(format!("Imported {} Thunderbird signature(s)", added));
                    if app.pdf_editor.as_ref().is_some_and(|e| {
                        e.signing && e.selected_sig.is_none() && e.stamp_preview.is_none()
                    }) {
                        if let Some(first) = app.signatures.first().map(|s| s.id.clone()) {
                            app.select_pdf_signature(&first);
                        }
                    }
                } else {
                    app.set_status("No Thunderbird signatures found");
                }
            },
        );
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
                ed.stamp_preview = None;
                ed.sig_png = None;
                ed.sig_dims = None;
            }
            if let Some(first) = self.signatures.first().map(|s| s.id.clone()) {
                self.select_pdf_signature(&first);
            }
        }
    }

    fn pdf_stamp_and_save(&mut self, cx: &mut Context<Self>) {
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
        let pdf_bytes = ed.pdf_bytes.clone();
        let page_idx = ed.page_idx;
        let placement = ed.placement;
        run_async_dialog(
            cx,
            move || -> Result<Option<std::path::PathBuf>, String> {
                let Some(path) = rfd::FileDialog::new()
                    .add_filter("PDF", &["pdf"])
                    .set_file_name(&default_name)
                    .save_file()
                else {
                    return Ok(None);
                };
                let out = pdf::stamp_pdf(&pdf_bytes, page_idx, &png, placement)?;
                std::fs::write(&path, &out).map_err(|e| e.to_string())?;
                Ok(Some(path))
            },
            |app, result, _cx| match result {
                Ok(Some(path)) => {
                    if let Some(ed) = app.pdf_editor.as_mut() {
                        ed.error.clear();
                    }
                    app.set_status(format!("Signed PDF saved to {}", path.display()));
                }
                Ok(None) => {}
                Err(e) => {
                    if let Some(ed) = app.pdf_editor.as_mut() {
                        ed.error = format!("Save failed: {e}");
                    }
                }
            },
        );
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

    fn pdf_drag_move(&mut self, pos: gpui::Point<gpui::Pixels>) -> bool {
        let Some(ed) = self.pdf_editor.as_mut() else {
            return false;
        };
        let Some(drag) = ed.drag else {
            return false;
        };
        let (pw, ph) = pdf_preview_size(ed);
        if pw <= 0.0 || ph <= 0.0 {
            return false;
        }
        let dx = (pos.x.as_f32() - drag.start_x) / pw;
        let dy = (pos.y.as_f32() - drag.start_y) / ph;
        let old = ed.placement;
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
        ed.placement != old
    }

    fn pdf_drag_end(&mut self) {
        if let Some(ed) = self.pdf_editor.as_mut() {
            ed.drag = None;
        }
    }

    fn pdf_place_text(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let png = match signature::render_typed_signature(text) {
            Ok(p) => p,
            Err(e) => {
                if let Some(ed) = self.pdf_editor.as_mut() {
                    ed.error = e;
                }
                return;
            }
        };
        let Some(dims) = signature::png_dimensions(&png) else {
            if let Some(ed) = self.pdf_editor.as_mut() {
                ed.error = "Text image is invalid".to_string();
            }
            return;
        };
        let Some(ed) = self.pdf_editor.as_ref() else {
            return;
        };
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = ed
            .preview_dir
            .join(format!("text-stamp-{}-{stamp}.png", std::process::id()));
        if let Err(e) = std::fs::write(&path, &png) {
            if let Some(ed) = self.pdf_editor.as_mut() {
                ed.error = format!("Cannot store text stamp: {e}");
            }
            return;
        }
        if let Some(ed) = self.pdf_editor.as_mut() {
            ed.selected_sig = None;
            ed.stamp_preview = Some(path);
            ed.sig_png = Some(png);
            ed.sig_dims = Some(dims);
            let geom = ed.pages[ed.page_idx].geometry;
            ed.placement = pdf_fit_placement([0.54, 0.70, 0.88, 0.82], dims, &geom);
            ed.error.clear();
        }
        self.set_status("Added text to the page");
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
                if (lx - x).abs() + (ly - y).abs() < 0.5 {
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
        let page_path = ed.pages[ed.page_idx].path.clone();
        let (pw, ph) = pdf_preview_size(ed);
        let page_count = ed.pages.len();
        let filename = ed.filename.clone();
        let page_idx = ed.page_idx;
        let signing = ed.signing;
        let zoom = ed.zoom;
        let attachment_idx = ed.attachment_idx;
        let selected_sig = ed.selected_sig.clone();
        let stamp_path = ed.stamp_preview.clone();
        let has_sig_png = ed.sig_png.is_some() && stamp_path.is_some();
        let view_w = ed.view_w;
        let view_h = ed.view_h;
        let mode = ed.mode;
        let error = ed.error.clone();
        let placement = ed.placement;
        let draw_bounds = ed.draw_bounds.clone();
        let strokes = ed.draw_strokes.clone();

        let toolbar = div()
            .id("pdf-toolbar")
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .px(px(14.0))
            .h(px(46.0))
            .flex_none()
            .w_full()
            .border_b_1()
            .border_color(p.border)
            .bg(p.surface)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child(filename),
            )
            .child(self.icon_button_compact(
                "pdf-prev-page",
                KitIcon::ChevronLeft,
                "Previous page",
                page_idx > 0,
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
                    .min_w(px(64.0))
                    .flex()
                    .justify_center()
                    .text_xs()
                    .text_color(p.muted)
                    .child(format!("{} / {}", page_idx + 1, page_count)),
            )
            .child(self.icon_button_compact(
                "pdf-next-page",
                KitIcon::ChevronRight,
                "Next page",
                page_idx + 1 < page_count,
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
            .child(div().w(px(1.0)).h(px(20.0)).mx(px(4.0)).bg(p.border))
            .child(self.icon_button_compact(
                "pdf-zoom-out",
                KitIcon::ZoomOut,
                "Zoom out",
                zoom > 0.51,
                cx,
                |app, _cx| {
                    if let Some(ed) = app.pdf_editor.as_mut() {
                        ed.zoom = (ed.zoom - 0.25).clamp(0.5, 3.0);
                    }
                },
            ))
            .child(
                div()
                    .min_w(px(44.0))
                    .flex()
                    .justify_center()
                    .text_xs()
                    .text_color(p.muted)
                    .child(format!("{}%", (zoom * 100.0).round() as i32)),
            )
            .child(self.icon_button_compact(
                "pdf-zoom-in",
                KitIcon::ZoomIn,
                "Zoom in",
                zoom < 2.99,
                cx,
                |app, _cx| {
                    if let Some(ed) = app.pdf_editor.as_mut() {
                        ed.zoom = (ed.zoom + 0.25).clamp(0.5, 3.0);
                    }
                },
            ))
            .child(self.small_button(
                "pdf-zoom-fit",
                "Fit",
                BtnStyle::Quiet,
                (zoom - 1.0).abs() > 0.01,
                cx,
                |app, _cx| {
                    if let Some(ed) = app.pdf_editor.as_mut() {
                        ed.zoom = 1.0;
                    }
                },
            ))
            .child(div().w(px(1.0)).h(px(20.0)).mx(px(4.0)).bg(p.border))
            .child(self.small_button(
                "pdf-download",
                "Download",
                BtnStyle::Normal,
                true,
                cx,
                move |app, cx| app.save_attachment(attachment_idx, cx),
            ))
            .child(if signing {
                self.small_button(
                    "pdf-sign-toggle",
                    "Done",
                    BtnStyle::Normal,
                    true,
                    cx,
                    |app, _cx| {
                        if let Some(ed) = app.pdf_editor.as_mut() {
                            ed.signing = false;
                            ed.drawing = false;
                            ed.drag = None;
                        }
                    },
                )
            } else {
                self.small_button(
                    "pdf-sign-toggle",
                    "Edit",
                    BtnStyle::Primary,
                    true,
                    cx,
                    |app, _cx| {
                        if let Some(ed) = app.pdf_editor.as_mut() {
                            ed.signing = true;
                            ed.error.clear();
                        }
                    },
                )
            })
            .child(div().w(px(1.0)).h(px(20.0)).mx(px(4.0)).bg(p.border))
            .child(self.icon_button_compact(
                "pdf-close",
                KitIcon::X,
                "Close (Esc)",
                true,
                cx,
                |app, _cx| app.close_overlays(),
            ));

        let mut page_box = div()
            .id("pdf-page-preview")
            .relative()
            .w(px(pw))
            .h(px(ph))
            .flex_none()
            .bg(hsla(0.0, 0.0, 1.0, 1.0))
            .border_1()
            .border_color(p.border)
            .shadow_2xl()
            .occlude()
            .child(
                img(page_path)
                    .w(px(pw))
                    .h(px(ph))
                    .object_fit(ObjectFit::Contain),
            );

        if signing {
            if let (Some(stamp_path), true) = (stamp_path.as_ref(), has_sig_png) {
                let [u0, v0, u1, v1] = placement;
                let x = u0 * pw;
                let y = v0 * ph;
                let w = ((u1 - u0) * pw).max(14.0);
                let h = ((v1 - v0) * ph).max(14.0);
                let sig_box = div()
                    .id("pdf-sig-placement")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(w))
                    .h(px(h))
                    .border_1()
                    .border_color(p.accent)
                    .cursor_pointer()
                    .occlude()
                    .tooltip(|window, cx| {
                        Tooltip::new("Drag to move; drag the corner to resize").build(window, cx)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|app, ev: &MouseDownEvent, _w, cx| {
                            gpui_base::GlobalState::suppress_text_selection(cx);
                            app.pdf_drag_start(PdfDragKind::Move, ev.position);
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
                    .child(
                        img(stamp_path.clone())
                            .w_full()
                            .h_full()
                            .object_fit(ObjectFit::Contain),
                    )
                    .child(
                        div()
                            .id("pdf-sig-resize")
                            .absolute()
                            .right(px(-1.0))
                            .bottom(px(-1.0))
                            .w(px(16.0))
                            .h(px(16.0))
                            .rounded_sm()
                            .bg(p.accent)
                            .border_1()
                            .border_color(p.surface)
                            .cursor_pointer()
                            .occlude()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(KitIcon::MoveDiagonal2)
                                    .size(px(10.0))
                                    .text_color(p.accent_fg),
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|app, ev: &MouseDownEvent, _w, cx| {
                                    gpui_base::GlobalState::suppress_text_selection(cx);
                                    app.pdf_drag_start(PdfDragKind::Resize, ev.position);
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            ),
                    );
                page_box = page_box.child(sig_box);
            }
        }

        let preview_col = div()
            .id("pdf-page-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_scroll()
            .restrict_scroll_to_axis()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .min_w(px(pw + 36.0))
                    .min_h(px(ph + 36.0))
                    .p(px(18.0))
                    .gap_3()
                    .child(page_box)
                    .when(signing && !has_sig_png, |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Choose a signature, draw, import, or add text below; then drag it on the page."),
                        )
                    })
                    .when(!error.is_empty(), |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(p.danger)
                                .child(error.clone()),
                        )
                    }),
            );

        let body = if signing {
            // Right sidebar: saved signatures + create controls.
            let mut sig_list = div().flex().flex_row().flex_wrap().gap(px(6.0)).w_full();
            if self.signatures.is_empty() {
                sig_list = sig_list.child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child("No saved signatures yet. Create or import one below."),
                );
            }
            for sig in &self.signatures {
                let selected = selected_sig.as_deref() == Some(sig.id.as_str());
                let path = signature::signature_path(&self.profile_dir, sig);
                let click_id = sig.id.clone();
                let del_id = sig.id.clone();
                let row = div()
                    .id(SharedString::from(format!("pdf-sig-{}", sig.id)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .w(px(150.0))
                    .h(px(40.0))
                    .flex_none()
                    .rounded_md()
                    .border_1()
                    .border_color(if selected { p.accent } else { p.border })
                    .bg(if selected {
                        p.accent.opacity(0.08)
                    } else {
                        p.surface
                    })
                    .pl(px(4.0))
                    .pr(px(2.0))
                    .cursor_pointer()
                    .hover(|s| s.border_color(p.accent.opacity(0.5)))
                    .on_click(cx.listener(move |app, _ev, _w, cx| {
                        app.select_pdf_signature(&click_id);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .w(px(48.0))
                            .h(px(28.0))
                            .flex_none()
                            .rounded_sm()
                            .bg(hsla(0.0, 0.0, 1.0, 1.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                img(path)
                                    .w(px(44.0))
                                    .h(px(24.0))
                                    .object_fit(ObjectFit::Contain),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(10.5))
                            .text_color(p.fg)
                            .child(sig.name.clone()),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("pdf-sig-del-{}", sig.id)))
                            .w(px(18.0))
                            .h(px(18.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |app, _ev: &MouseDownEvent, _w, cx| {
                                    cx.stop_propagation();
                                    app.pdf_delete_signature(&del_id);
                                    cx.notify();
                                }),
                            )
                            .child(Icon::new(KitIcon::X).size(px(11.0)).text_color(p.muted)),
                    );
                sig_list = sig_list.child(row);
            }
            let mut modes = div().flex().flex_row().gap_1();
            for (m, label, id) in [
                (PdfSigMode::Type, "Type", "pdf-mode-type"),
                (PdfSigMode::Draw, "Draw", "pdf-mode-draw"),
                (PdfSigMode::Upload, "Import", "pdf-mode-upload"),
            ] {
                modes = modes.child(self.chip(id, label, mode == m, cx, move |app, _cx| {
                    if let Some(ed) = app.pdf_editor.as_mut() {
                        ed.mode = m;
                        ed.error.clear();
                    }
                }));
            }

            let mode_body = match mode {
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
                    .child(self.small_button(
                        "pdf-sig-type-create",
                        "Use typed signature",
                        BtnStyle::Normal,
                        !self.pdf_sig_text.trim().is_empty(),
                        cx,
                        |app, _cx| app.pdf_create_typed(),
                    ))
                    .into_any_element(),
                PdfSigMode::Draw => {
                    let bounds_cell = draw_bounds.clone();
                    let stroke_copy = strokes.clone();
                    let fg = hsla(0.0, 0.0, 0.18, 1.0);
                    let draw_canvas = canvas(
                        move |bounds, _window, _cx| {
                            bounds_cell.set(bounds);
                        },
                        move |bounds, _prepaint, window, _cx| {
                            for s in &stroke_copy {
                                if s.is_empty() {
                                    continue;
                                }
                                let mut pb = PathBuilder::stroke(px(1.8)).with_style(
                                    gpui::PathStyle::Stroke(gpui::StrokeOptions {
                                        line_width: 1.8,
                                        line_cap: gpui::LineCap::Round,
                                        line_join: gpui::LineJoin::Round,
                                        ..Default::default()
                                    }),
                                );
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
                        .flex_none()
                        .rounded_md()
                        .border_1()
                        .border_color(p.border)
                        .bg(hsla(0.0, 0.0, 1.0, 1.0))
                        .overflow_hidden()
                        .occlude()
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|app, ev: &MouseDownEvent, _w, cx| {
                                gpui_base::GlobalState::suppress_text_selection(cx);
                                cx.stop_propagation();
                                app.pdf_draw_start(ev.position);
                                cx.notify();
                            }),
                        )
                        .on_mouse_move(cx.listener(|app, ev: &MouseMoveEvent, _w, cx| {
                            if app.pdf_editor.as_ref().is_some_and(|e| e.drawing) {
                                cx.stop_propagation();
                                app.pdf_draw_move(ev.position);
                                cx.notify();
                            }
                        }))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|app, _ev, _w, cx| {
                                if app.pdf_editor.as_ref().is_some_and(|e| e.drawing) {
                                    cx.stop_propagation();
                                    app.pdf_draw_end();
                                    cx.notify();
                                }
                            }),
                        )
                        .child(draw_canvas);
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(draw_area)
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Draw your signature in the white box above."),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(self.small_button(
                                    "pdf-draw-clear",
                                    "Clear",
                                    BtnStyle::Quiet,
                                    !strokes.is_empty(),
                                    cx,
                                    |app, _cx| {
                                        if let Some(ed) = app.pdf_editor.as_mut() {
                                            ed.draw_strokes.clear();
                                            ed.drawing = false;
                                        }
                                    },
                                ))
                                .child(self.small_button(
                                    "pdf-draw-save",
                                    "Save drawn signature",
                                    BtnStyle::Normal,
                                    !strokes.is_empty(),
                                    cx,
                                    |app, _cx| app.pdf_create_drawn(),
                                )),
                        )
                        .into_any_element()
                }
                PdfSigMode::Upload => {
                    let image_card = div()
                        .id("pdf-sig-upload-box")
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .w_full()
                        .rounded_md()
                        .border_1()
                        .border_color(p.border)
                        .bg(p.surface)
                        .px(px(8.0))
                        .py(px(7.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover).border_color(p.accent.opacity(0.5)))
                        .on_click(cx.listener(|app, _ev, _w, cx| {
                            app.pdf_upload_signature(cx);
                            cx.notify();
                        }))
                        .child(
                            div()
                                .w(px(26.0))
                                .h(px(26.0))
                                .flex_none()
                                .rounded_md()
                                .bg(p.accent.opacity(0.12))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(KitIcon::Upload)
                                        .size(px(14.0))
                                        .text_color(p.accent),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.fg)
                                        .child("Image file"),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(p.muted)
                                        .child("PNG or JPEG; white background removed"),
                                ),
                        );
                    let tb_card = div()
                        .id("pdf-sig-import-tb")
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .w_full()
                        .rounded_md()
                        .border_1()
                        .border_color(p.border)
                        .bg(p.surface)
                        .px(px(8.0))
                        .py(px(7.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover).border_color(p.accent.opacity(0.5)))
                        .on_click(cx.listener(|app, _ev, _w, cx| {
                            app.pdf_import_thunderbird_signatures(cx);
                            cx.notify();
                        }))
                        .child(
                            div()
                                .w(px(26.0))
                                .h(px(26.0))
                                .flex_none()
                                .rounded_md()
                                .bg(p.soft)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(KitIcon::Import)
                                        .size(px(14.0))
                                        .text_color(p.muted),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.fg)
                                        .child("Thunderbird signatures"),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(p.muted)
                                        .child("Imports saved PDF signatures from Thunderbird"),
                                ),
                        );
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(image_card)
                        .child(tb_card)
                        .into_any_element()
                }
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
                .w(px(336.0))
                .flex_none()
                .h_full()
                .overflow_y_scroll()
                .border_l_1()
                .border_color(p.border)
                .bg(p.surface)
                .p(px(12.0))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.muted)
                        .child("SAVED SIGNATURES"),
                )
                .child(sig_list)
                .child(
                    div()
                        .pt(px(4.0))
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.muted)
                        .child("CREATE OR IMPORT SIGNATURE"),
                )
                .child(modes)
                .child(mode_body)
                .child(
                    div()
                        .pt(px(4.0))
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.muted)
                        .child("ADD TEXT OR DATE"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(match self.inputs.get(&FieldId::PdfText) {
                                    Some(state) => div()
                                        .w_full()
                                        .child(Input::new(state))
                                        .into_any_element(),
                                    None => div().into_any_element(),
                                }),
                        )
                        .child(self.small_button(
                            "pdf-text-place",
                            "Place",
                            BtnStyle::Normal,
                            !self.pdf_text.trim().is_empty(),
                            cx,
                            |app, _cx| {
                                let text = app.pdf_text.trim().to_string();
                                app.pdf_place_text(&text);
                            },
                        ))
                        .child(self.small_button(
                            "pdf-text-date",
                            "Today",
                            BtnStyle::Quiet,
                            true,
                            cx,
                            |app, _cx| {
                                let date = rustbird_mime::format_date(rustbird_mime::now_unix());
                                app.pdf_text = date.clone();
                                app.pdf_place_text(&date);
                            },
                        )),
                )
                .when(has_sig_png, |d| {
                    d.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.muted)
                                    .child("Drag on the page to move; drag the corner to resize. Arrow keys nudge."),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(self.small_button(
                                        "pdf-stamp-reset",
                                        "Reset position",
                                        BtnStyle::Quiet,
                                        true,
                                        cx,
                                        |app, _cx| {
                                            if let Some(ed) = app.pdf_editor.as_mut() {
                                                if let Some(dims) = ed.sig_dims {
                                                    let geom = ed.pages[ed.page_idx].geometry;
                                                    ed.placement = pdf_fit_placement(
                                                        [0.58, 0.72, 0.90, 0.84],
                                                        dims,
                                                        &geom,
                                                    );
                                                    ed.error.clear();
                                                }
                                            }
                                        },
                                    ))
                                    .child(self.small_button(
                                        "pdf-stamp-remove",
                                        "Remove",
                                        BtnStyle::Quiet,
                                        true,
                                        cx,
                                        |app, _cx| {
                                            if let Some(ed) = app.pdf_editor.as_mut() {
                                                ed.selected_sig = None;
                                                ed.stamp_preview = None;
                                                ed.sig_png = None;
                                                ed.sig_dims = None;
                                                ed.drag = None;
                                                ed.error.clear();
                                            }
                                        },
                                    )),
                            ),
                    )
                })
                .child(
                    div()
                        .pt(px(6.0))
                        .child(self.small_button(
                            "pdf-stamp-save",
                            "Save edited PDF",
                            BtnStyle::Primary,
                            has_sig_png,
                            cx,
                            |app, cx| app.pdf_stamp_and_save(cx),
                        )),
                );

            div()
                .id("pdf-viewer-body")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(toolbar)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .bg(p.soft.opacity(0.42))
                        .child(preview_col)
                        .child(sidebar),
                )
        } else {
            div()
                .id("pdf-viewer-body")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(toolbar)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .bg(p.soft.opacity(0.42))
                        .child(preview_col),
                )
        };
        // Single compact Thunderbird-style viewer toolbar instead of a
        // separate dialog title bar stacked above the PDF controls.
        div()
            .id("overlay-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(0.0, 0.0, 0.0, 0.4))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                gpui_base::GlobalState::suppress_text_selection(cx);
            })
            .on_click(cx.listener(|app, _ev, _w, cx| {
                app.close_overlays();
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|app, _ev, _w, cx| {
                    app.close_overlays();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("overlay-panel")
                    .occlude()
                    .flex()
                    .flex_col()
                    .relative()
                    .w(px(view_w))
                    .h(px(view_h))
                    .rounded(px(14.0))
                    .bg(p.surface)
                    .text_color(p.fg)
                    .border_1()
                    .border_color(p.border)
                    .shadow_2xl()
                    .overflow_hidden()
                    .on_click(|_ev, _w, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_ev, _w, cx| cx.stop_propagation())
                    .child(body)
                    .child(
                        div()
                            .id("pdf-resize-handle")
                            .absolute()
                            .right(px(4.0))
                            .bottom(px(4.0))
                            .w(px(20.0))
                            .h(px(20.0))
                            .rounded_md()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .tooltip(|window, cx| Tooltip::new("Drag to resize").build(window, cx))
                            .occlude()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |app, ev: &MouseDownEvent, _w, cx| {
                                    app.pdf_resize = Some((
                                        ev.position.x.as_f32(),
                                        ev.position.y.as_f32(),
                                        view_w,
                                        view_h,
                                    ));
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .child(
                                Icon::new(KitIcon::Maximize2)
                                    .size(px(12.0))
                                    .text_color(p.muted),
                            ),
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
                    .child(format!("\"{}\" will be moved to Trash.", subject)),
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
                        |app, cx| {
                            app.confirm_delete = false;
                            app.act_selected("delete", cx);
                        },
                    )),
            );
        self.overlay_shell("Delete Message", 440.0, 240.0, cx, body.into_any_element())
    }

    fn folder_delete_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let name = self.folder_delete_target.clone().unwrap_or_default();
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
                    .child("Delete this folder?"),
            )
            .child(div().text_sm().text_color(p.muted).child(format!(
                "Folder \"{}\" and all messages in it will be deleted.",
                name
            )))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .justify_end()
                    .pt(px(6.0))
                    .child(self.button(
                        "folder-delete-cancel",
                        "Cancel",
                        BtnStyle::Normal,
                        true,
                        cx,
                        |app, _cx| app.folder_delete_target = None,
                    ))
                    .child(self.button(
                        "folder-delete-yes",
                        "Delete",
                        BtnStyle::Danger,
                        true,
                        cx,
                        |app, _cx| {
                            let Some(name) = app.folder_delete_target.take() else {
                                return;
                            };
                            match app.store.delete_folder(&name) {
                                Ok(()) => {
                                    let was_selected = app.selected_folder == name;
                                    app.refresh_folders();
                                    if was_selected {
                                        if let Some(f) = app.default_folder() {
                                            app.select_folder(&f);
                                        }
                                    }
                                    app.set_status(format!("Deleted folder \"{}\"", name));
                                }
                                Err(e) => app.set_status(format!("Delete folder failed: {}", e)),
                            }
                        },
                    )),
            );
        self.overlay_shell("Delete Folder", 440.0, 230.0, cx, body.into_any_element())
    }

    fn move_menu_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let current = self.selected_message_folder();
        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        for f in &self.folders {
            if f.name == current {
                continue;
            }
            let name = f.name.clone();
            rows.push(
                div()
                    .id(SharedString::from(format!("move-to-{}", f.name)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(10.0))
                    .h(px(32.0))
                    .flex_none()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(move |app, _ev, _w, cx| {
                        app.move_selected_to(&name);
                        cx.notify();
                    }))
                    .child(
                        Icon::new(folder_icon(&f.name))
                            .size(px(15.0))
                            .text_color(p.muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .text_color(p.fg)
                            .child(self.folder_display_path(&f.name)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(f.total.to_string()),
                    )
                    .into_any_element(),
            );
        }
        let body = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .p_3()
            .child(
                div()
                    .px(px(10.0))
                    .pb(px(6.0))
                    .text_xs()
                    .text_color(p.muted)
                    .child("Move selected message(s) to folder"),
            )
            .children(rows);
        self.overlay_shell("Move To", 380.0, 460.0, cx, body.into_any_element())
    }

    fn ctx_item(
        &self,
        id: &'static str,
        icon: KitIcon,
        label: &str,
        cx: &mut Context<Self>,
        f: impl Fn(&mut DesignApp, &mut Context<DesignApp>) + 'static,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        div()
            .id(id)
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(10.0))
            .h(px(30.0))
            .flex_none()
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .on_click(cx.listener(move |app, _ev, _w, cx| {
                app.context_menu = None;
                f(app, cx);
                cx.notify();
            }))
            .child(Icon::new(icon).size(px(14.0)).text_color(p.muted))
            .child(div().text_sm().text_color(p.fg).child(label.to_string()))
            .into_any_element()
    }

    fn context_menu_layer(&self, x: f32, y: f32, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let selected_meta = self
            .selected_id
            .as_ref()
            .and_then(|id| self.metas.iter().find(|m| &m.id == id));
        let flagged = selected_meta
            .map(|m| m.flags.contains(Flags::FLAGGED))
            .unwrap_or(false);
        let unread = selected_meta.map(|m| m.is_unread()).unwrap_or(false);
        let not_inbox = selected_meta
            .map(|m| special_folder(&m.folder) != Some(SpecialFolder::Inbox))
            .unwrap_or(false);
        let sep = || {
            div()
                .h(px(1.0))
                .my(px(4.0))
                .mx(px(6.0))
                .flex_none()
                .bg(p.border)
                .into_any_element()
        };
        let menu = div()
            .id("msg-context-menu")
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(210.0))
            .flex()
            .flex_col()
            .py(px(4.0))
            .rounded_lg()
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .shadow_2xl()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_ev, _w, cx| cx.stop_propagation())
            .child(
                self.ctx_item("ctx-reply", KitIcon::Reply, "Reply", cx, |app, cx| {
                    app.compose_reply(false, cx)
                }),
            )
            .child(self.ctx_item(
                "ctx-reply-all",
                KitIcon::ReplyAll,
                "Reply All",
                cx,
                |app, cx| app.compose_reply(true, cx),
            ))
            .child(
                self.ctx_item("ctx-forward", KitIcon::Forward, "Forward", cx, |app, cx| {
                    app.compose_forward(cx)
                }),
            )
            .child(sep())
            .child(self.ctx_item(
                "ctx-read",
                if unread {
                    KitIcon::MailOpen
                } else {
                    KitIcon::Mail
                },
                if unread { "Mark Read" } else { "Mark Unread" },
                cx,
                |app, cx| app.act_selected("read", cx),
            ))
            .child(self.ctx_item(
                "ctx-star",
                if flagged {
                    KitIcon::StarOff
                } else {
                    KitIcon::Star
                },
                if flagged { "Remove Star" } else { "Star" },
                cx,
                |app, cx| app.act_selected("flag", cx),
            ))
            .child(self.ctx_item(
                "ctx-archive",
                KitIcon::Archive,
                "Archive",
                cx,
                |app, cx| app.act_selected("archive", cx),
            ))
            .child(
                self.ctx_item("ctx-move", KitIcon::Folder, "Move To...", cx, |app, _cx| {
                    app.show_move_menu = true
                }),
            )
            .when(not_inbox, |d| {
                d.child(self.ctx_item(
                    "ctx-move-back-inbox",
                    KitIcon::Inbox,
                    "Move back to Inbox",
                    cx,
                    |app, _cx| app.move_back_to_inbox(),
                ))
            })
            .child(self.ctx_item(
                "ctx-save-eml",
                KitIcon::Download,
                "Save as .eml...",
                cx,
                |app, cx| app.save_message_eml(cx),
            ))
            .child(sep())
            .child(
                self.ctx_item("ctx-delete", KitIcon::Trash, "Delete", cx, |app, cx| {
                    if app.settings.confirm_delete {
                        app.confirm_delete = true;
                    } else {
                        app.act_selected("delete", cx);
                    }
                }),
            );
        div()
            .id("ctx-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|app, _ev, _w, cx| {
                    app.context_menu = None;
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|app, _ev, _w, cx| {
                    app.context_menu = None;
                    cx.notify();
                }),
            )
            .child(menu)
            .into_any_element()
    }

    #[allow(clippy::type_complexity)]
    fn folder_menu_layer(
        &self,
        state: FolderMenuState,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        let name = state.name.clone();
        let rename_name = name.clone();
        let delete_name = name.clone();
        let item =
            |id: &'static str,
             icon: KitIcon,
             label: &str,
             cx: &mut Context<Self>,
             f: Box<dyn Fn(&mut DesignApp, &mut Context<DesignApp>) + 'static>| {
                div()
                    .id(id)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(10.0))
                    .h(px(30.0))
                    .flex_none()
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(move |app, _ev, _w, cx| {
                        app.folder_menu = None;
                        f(app, cx);
                        cx.notify();
                    }))
                    .child(Icon::new(icon).size(px(14.0)).text_color(p.muted))
                    .child(div().text_sm().text_color(p.fg).child(label.to_string()))
                    .into_any_element()
            };
        let mut menu = div()
            .id("folder-context-menu")
            .absolute()
            .left(px(state.x))
            .top(px(state.y))
            .w(px(190.0))
            .flex()
            .flex_col()
            .py(px(4.0))
            .rounded_lg()
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .shadow_2xl()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_ev, _w, cx| cx.stop_propagation())
            .child(item(
                "folder-ctx-rename",
                KitIcon::PenLine,
                "Rename folder",
                cx,
                Box::new(move |app, _cx| app.start_rename_folder(&rename_name)),
            ));
        if special_folder(&name) != Some(SpecialFolder::Inbox) {
            menu = menu.child(item(
                "folder-ctx-delete",
                KitIcon::Trash,
                "Delete folder",
                cx,
                Box::new(move |app, _cx| app.folder_delete_target = Some(delete_name.clone())),
            ));
        }
        div()
            .id("folder-ctx-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|app, _ev, _w, cx| {
                    app.folder_menu = None;
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|app, _ev, _w, cx| {
                    app.folder_menu = None;
                    cx.notify();
                }),
            )
            .child(menu)
            .into_any_element()
    }
    #[allow(clippy::type_complexity)]
    fn reading_menu_layer(
        &self,
        x: f32,
        y: f32,
        target: ReadingMenuTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        let has_selection = gpui_base::TextSelection::has_selection(window, cx);
        let subject = self
            .message
            .as_ref()
            .map(|m| {
                if m.subject.trim().is_empty() {
                    "(no subject)".to_string()
                } else {
                    m.subject.clone()
                }
            })
            .unwrap_or_default();
        let body_text = self
            .message
            .as_ref()
            .map(|m| {
                if !m.text_body.trim().is_empty() {
                    m.text_body.clone()
                } else if let Some(html) = &m.html_body {
                    html.clone()
                } else {
                    String::new()
                }
            })
            .unwrap_or_default();
        let from_label = self
            .message
            .as_ref()
            .map(|m| format_addresses(&m.from))
            .unwrap_or_default();
        let item = |id: &'static str,
                    label: &'static str,
                    enabled: bool,
                    cx: &mut Context<Self>,
                    f: Box<
            dyn Fn(&mut DesignApp, &mut Window, &mut Context<DesignApp>) + 'static,
        >| {
            div()
                .id(id)
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px(px(10.0))
                .h(px(30.0))
                .flex_none()
                .when(enabled, |d| d.cursor_pointer().hover(|s| s.bg(p.hover)))
                .when(!enabled, |d| d.opacity(0.45))
                .on_click(cx.listener(move |app, _ev, window, cx| {
                    if !enabled {
                        return;
                    }
                    app.reading_menu = None;
                    f(app, window, cx);
                    cx.notify();
                }))
                .child(Icon::new(KitIcon::Copy).size(px(14.0)).text_color(p.muted))
                .child(div().text_sm().text_color(p.fg).child(label))
                .into_any_element()
        };
        let copy_selection = |cx: &mut Context<Self>| {
            item(
                "reading-copy-selection",
                "Copy selection",
                true,
                cx,
                Box::new(|app, window, cx| {
                    let text = gpui_base::TextSelection::selected_text(window, cx)
                        .trim()
                        .to_string();
                    if !text.is_empty() {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                        app.set_status("Copied selection");
                    }
                }),
            )
        };
        let mut menu = div()
            .id("reading-context-menu")
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(220.0))
            .flex()
            .flex_col()
            .py(px(4.0))
            .rounded_lg()
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .shadow_2xl()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_ev, _w, cx| cx.stop_propagation());
        match target {
            ReadingMenuTarget::Body => {
                if has_selection {
                    menu = menu.child(copy_selection(cx));
                }
                menu = menu.child(item(
                    "reading-copy-body",
                    "Copy message text",
                    !body_text.is_empty(),
                    cx,
                    Box::new(move |app, _window, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(body_text.clone()));
                        app.set_status("Copied message text");
                    }),
                ));
            }
            ReadingMenuTarget::Subject => {
                if has_selection {
                    menu = menu.child(copy_selection(cx));
                }
                menu = menu.child(item(
                    "reading-copy-subject",
                    "Copy subject",
                    !subject.is_empty(),
                    cx,
                    Box::new(move |app, _window, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(subject.clone()));
                        app.set_status("Copied subject");
                    }),
                ));
            }
            ReadingMenuTarget::Sender => {
                menu = menu.child(item(
                    "reading-copy-from",
                    "Copy sender",
                    !from_label.is_empty(),
                    cx,
                    Box::new(move |app, _window, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(from_label.clone()));
                        app.set_status("Copied sender");
                    }),
                ));
            }
        }
        div()
            .id("reading-ctx-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|app, _ev, _w, cx| {
                    app.reading_menu = None;
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|app, _ev, _w, cx| {
                    app.reading_menu = None;
                    cx.notify();
                }),
            )
            .child(menu)
            .into_any_element()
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
                    .child("Bloodbird"),
            )
            .child(div().text_sm().text_color(p.muted).child(
                "A Rustbird fork - a Thunderbird-style desktop mail client written in Rust.",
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
        self.overlay_shell("About Bloodbird", 440.0, 360.0, cx, body.into_any_element())
    }

    // ------------------------------------------------------------ UI helpers
    pub fn button(
        &self,
        id: impl Into<gpui::ElementId>,
        label: &str,
        kind: BtnStyle,
        enabled: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut DesignApp, &mut Context<DesignApp>) + 'static,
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

    pub fn small_button(
        &self,
        id: impl Into<gpui::ElementId>,
        label: &str,
        kind: BtnStyle,
        enabled: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut DesignApp, &mut Context<DesignApp>) + 'static,
    ) -> gpui::AnyElement {
        let b = Button::new(id)
            .label(label.to_string())
            .small()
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

    pub fn action_button(
        id: impl Into<gpui::ElementId>,
        icon: KitIcon,
        label: &str,
        kind: BtnStyle,
        enabled: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut DesignApp, &mut Context<DesignApp>) + 'static,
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

    pub fn icon_button(
        &self,
        id: impl Into<gpui::ElementId>,
        icon: KitIcon,
        tooltip: &str,
        enabled: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut DesignApp, &mut Context<DesignApp>) + 'static,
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

    pub fn icon_button_compact(
        &self,
        id: impl Into<gpui::ElementId>,
        icon: KitIcon,
        tooltip: &str,
        enabled: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut DesignApp, &mut Context<DesignApp>) + 'static,
    ) -> gpui::AnyElement {
        div()
            .flex_none()
            .child(
                Button::new(id)
                    .ghost()
                    .icon(Icon::new(icon).size(px(13.0)))
                    .h(px(22.0))
                    .w(px(22.0))
                    .min_w(px(22.0))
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

    pub fn chip(
        &self,
        id: impl Into<gpui::ElementId>,
        label: &str,
        active: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut DesignApp, &mut Context<DesignApp>) + 'static,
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

    pub fn text_input(
        &self,
        field: FieldId,
        id: &'static str,
        _multiline: bool,
        _cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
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

    pub fn field_row(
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

    pub fn avatar(&self, name: &str, size_px: f32) -> gpui::AnyElement {
        Avatar::new()
            .name(name.to_string())
            .with_size(px(size_px))
            .into_any_element()
    }

    pub fn toggle_row(
        &self,
        id: &'static str,
        label: &str,
        desc: &str,
        value: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut DesignApp, &mut Context<DesignApp>) + 'static,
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

    pub fn close_overlays(&mut self) {
        self.show_event_editor = false;
        self.confirm_delete = false;
        self.show_about = false;
        self.backup_key_popup = None;
        self.backup_import_pending = None;
        self.backup_rekey_path = None;
        self.backup_key.clear();
        self.show_move_menu = false;
        self.context_menu = None;
        self.folder_menu = None;
        self.reading_menu = None;
        self.pdf_resize = None;
        self.folder_delete_target = None;
        if let Some(ed) = self.pdf_editor.take() {
            let _ = std::fs::remove_dir_all(&ed.preview_dir);
        }
        self.blur_fields();
    }

    pub fn overlay_shell(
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
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(0.0, 0.0, 0.0, 0.4))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                gpui_base::GlobalState::suppress_text_selection(cx);
            })
            .on_click(cx.listener(|app, _ev, _w, cx| {
                app.close_overlays();
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|app, _ev, _w, cx| {
                    app.close_overlays();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("overlay-panel")
                    .occlude()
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
                    .on_click(|_ev, _w, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_ev, _w, cx| cx.stop_propagation())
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
                                        app.close_overlays();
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

    // ------------------------------------------------------------ chrome
    pub fn title_bar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let tabs: [(AppView, KitIcon, &'static str, &'static str); 5] = [
            (AppView::Mail, KitIcon::Mail, "Mail", "nav-mail"),
            (
                AppView::AddressBook,
                KitIcon::BookUser,
                "Address Book",
                "nav-addr",
            ),
            (
                AppView::Calendar,
                KitIcon::CalendarDays,
                "Calendar",
                "nav-cal",
            ),
            (AppView::Tasks, KitIcon::ClipboardList, "Tasks", "nav-tasks"),
            (
                AppView::Settings,
                KitIcon::Settings,
                "Settings",
                "nav-settings",
            ),
        ];
        let mut left = div().flex().flex_row().items_center().flex_none().child(
            div()
                .w(px(26.0))
                .h(px(26.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .child(app_icon("app-icon-title", 19.0, 5.0)),
        );
        let mut nav = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .pl(px(10.0))
            // Nav icons live inside TitleBar's drag area; occlude them so
            // Windows hit-testing delivers normal clicks instead of caption
            // drags.
            .occlude();
        for (view, icon, label, id) in tabs {
            let active = self.view == view;
            let mut btn = div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .w(px(26.0))
                .h(px(26.0))
                .flex_none()
                .rounded_md()
                .cursor_pointer()
                .on_click(cx.listener(move |app, _ev, _w, cx| {
                    app.switch_view(view);
                    cx.notify();
                }))
                .tooltip(move |window, cx| Tooltip::new(label.to_string()).build(window, cx))
                .child(Icon::new(icon).size(px(14.0)).text_color(if active {
                    p.accent
                } else {
                    p.muted
                }));
            if active {
                btn = btn.bg(p.accent.opacity(0.12));
            } else {
                btn = btn.hover(|s| s.bg(p.hover));
            }
            let btn = if view == AppView::Mail {
                div().pl(px(5.0)).child(btn)
            } else {
                div().child(btn)
            };
            nav = nav.child(btn);
        }
        left = left.child(nav);
        let mut bar = TitleBar::new().child(left).overflow_hidden();
        if self.view == AppView::Mail {
            bar = bar.child(div().flex_1().min_w(px(16.0))).child(
                div()
                    .w(px(280.0))
                    .min_w(px(160.0))
                    .h(px(24.0))
                    .overflow_hidden()
                    .flex_none()
                    .child(self.search_box()),
            );
        } else {
            bar = bar.child(div().flex_1());
        }
        bar.child(div().w(px(120.0))).into_any_element()
    }

    pub fn status_bar(&self, p: &Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let busy = self.pending.is_some();
        let link = self.hovered_link.clone();
        let link_left =
            link.is_some() && self.settings.link_status_location == LinkStatusLocation::Left;
        let link_right =
            link.is_some() && self.settings.link_status_location == LinkStatusLocation::Right;
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .px(px(10.0))
            .h(px(20.0))
            .flex_none()
            .bg(p.sidebar)
            .border_t_1()
            .border_color(p.border)
            .text_xs()
            .text_color(p.muted)
            .child({
                let has_error = !self.sync_errors.is_empty()
                    || self.status.starts_with("Failed:")
                    || self.status.starts_with("ERR:");
                let status_text = if link_left {
                    link.clone().unwrap_or_default()
                } else if busy && self.status == self.pending_label {
                    String::new()
                } else {
                    self.status.clone()
                };
                let full_tip = wrap_tooltip_text(&status_text);
                div()
                    .id("status-text")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(link_left, |d| d.text_color(p.accent))
                    .when(has_error, |d| {
                        d.text_color(p.danger)
                            .cursor_pointer()
                            .tooltip(move |window, cx| {
                                Tooltip::new(full_tip.clone()).build(window, cx)
                            })
                            .on_click(cx.listener(|app, _ev, _window, cx| {
                                if !app.sync_errors.is_empty() {
                                    app.show_sync_details = true;
                                } else {
                                    app.open_account_problem(None, cx);
                                }
                                cx.notify();
                            }))
                    })
                    .child(status_text)
            })
            .when(busy, |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_color(p.accent)
                        .child(self.pending_label.clone()),
                )
            })
            .child(
                div()
                    .flex_none()
                    .max_w(px(420.0))
                    .truncate()
                    .when(link_right, |d| d.text_color(p.accent))
                    .child(if link_right {
                        link.unwrap_or_default()
                    } else {
                        format!(
                            "{} account(s) · {} folder(s)",
                            self.profile.accounts.len(),
                            self.folders.len()
                        )
                    }),
            )
            .into_any_element()
    }
}

impl Render for DesignApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let WindowBounds::Windowed(b) | WindowBounds::Fullscreen(b) = window.window_bounds() {
            let next = [
                b.origin.x.as_f32(),
                b.origin.y.as_f32(),
                b.size.width.as_f32(),
                b.size.height.as_f32(),
            ];
            if next.iter().all(|v| v.is_finite()) && next[2] > 200.0 && next[3] > 200.0 {
                let changed = self
                    .settings
                    .window_bounds
                    .map(|old| {
                        old.iter()
                            .zip(next.iter())
                            .any(|(a, b)| (a - b).abs() > 1.0)
                    })
                    .unwrap_or(true);
                if changed {
                    self.settings.window_bounds = Some(next);
                    self.layout_dirty = true;
                }
            }
        }
        let mailto = self.pending_mailto.lock().ok().and_then(|mut m| m.take());
        if let Some(_mailto) = mailto {
            // mailto links are handled by the compose window in this app.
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
        let want_mode = self.settings.theme.resolve(window.appearance());
        if self.applied_mode != Some(want_mode) {
            self.applied_mode = Some(want_mode);
            apply_theme_mode(want_mode, self.settings.theme, cx);
        }
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if now_secs - self.last_reminder_check >= 30 {
            self.last_reminder_check = now_secs;
            self.cal_check_reminders(now_secs, cx);
        }
        let p = palette(cx);
        let content: gpui::AnyElement = match self.view {
            AppView::Mail => self.mail_view(window, cx),
            AppView::AddressBook => self.addressbook_tab(cx),
            AppView::Calendar => self.calendar_view(cx),
            AppView::Tasks => self.tasks_tab(cx),
            AppView::Settings => self.settings_tab(cx),
        };
        let mut content_area = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(content);
        if self.pdf_editor.is_some() {
            content_area = content_area.child(self.pdf_editor_overlay(cx));
        } else if self.confirm_delete {
            content_area = content_area.child(self.confirm_delete_overlay(cx));
        } else if self.folder_delete_target.is_some() {
            content_area = content_area.child(self.folder_delete_overlay(cx));
        } else if self.backup_key_popup.is_some() {
            content_area = content_area.child(self.backup_key_overlay(cx));
        } else if self.backup_import_pending.is_some() || self.backup_rekey_path.is_some() {
            content_area = content_area.child(self.backup_key_input_overlay(cx));
        } else if self.show_move_menu {
            content_area = content_area.child(self.move_menu_overlay(cx));
        } else if self.show_key_rotation {
            content_area = content_area.child(self.key_rotation_overlay(cx));
        } else if self.show_sync_details {
            content_area = content_area.child(self.sync_details_overlay(cx));
        } else if self.show_about {
            content_area = content_area.child(self.about_overlay(cx));
        } else if self.show_event_editor {
            content_area = content_area.child(self.event_editor_overlay(cx));
        }
        let mut root = div()
            .id("root")
            .relative()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|app, ev: &KeyDownEvent, window, cx| {
                let focused_input = app.focused_field(window, cx).is_some();
                app.handle_root_key(ev, focused_input, window, cx);
            }))
            .on_mouse_move(cx.listener(|app, ev: &MouseMoveEvent, window, cx| {
                if let Some((sx, sy, sw, sh)) = app.pdf_resize {
                    let vp = window.viewport_size();
                    let max_w = (vp.width.as_f32() - 24.0).max(720.0);
                    let max_h = (vp.height.as_f32() - 110.0).max(480.0);
                    let nw = (sw + ev.position.x.as_f32() - sx).clamp(720.0, max_w);
                    let nh = (sh + ev.position.y.as_f32() - sy).clamp(480.0, max_h);
                    if let Some(ed) = app.pdf_editor.as_mut() {
                        if ed.view_w != nw || ed.view_h != nh {
                            ed.view_w = nw;
                            ed.view_h = nh;
                            cx.notify();
                        }
                    }
                    return;
                }
                if app.pdf_editor.as_ref().is_some_and(|e| e.drag.is_some()) {
                    if app.pdf_drag_move(ev.position) {
                        cx.notify();
                    }
                    return;
                }
                if let Some((key, start_x, start_w)) = app.col_drag {
                    let dx = ev.position.x.as_f32() - start_x;
                    app.set_col_width(key, start_w + dx);
                    cx.notify();
                    return;
                }
                if let Some(d) = app.drag {
                    let dx = ev.position.x.as_f32() - d.start_x;
                    match d.kind {
                        PaneKind::Folder => {
                            app.folder_width = (d.start_width + dx).clamp(160.0, 420.0);
                        }
                        PaneKind::List => {
                            app.list_width = (d.start_width + dx).clamp(260.0, 760.0);
                        }
                    }
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|app, _ev, _w, cx| {
                    let pane_drag = app.drag.take().is_some();
                    let col_drag = app.col_drag.take().is_some();
                    if pane_drag || col_drag {
                        app.persist_layout();
                    }
                    let mut had = pane_drag || col_drag;
                    if app.pdf_resize.take().is_some() {
                        had = true;
                    }
                    if app.pdf_editor.as_ref().is_some_and(|e| e.drag.is_some()) {
                        app.pdf_drag_end();
                        had = true;
                    }
                    if app.account_drag_target.take().is_some() {
                        cx.notify();
                    }
                    if had {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|app, _ev, _w, cx| {
                    if app.reading_menu.take().is_some()
                        || app.context_menu.take().is_some()
                        || app.folder_menu.take().is_some()
                    {
                        cx.notify();
                    }
                }),
            )
            .size_full()
            .flex()
            .flex_col()
            .bg(p.surface)
            .text_color(p.fg)
            .child(gpui_base::TextSelectionLayer)
            .child(self.title_bar(cx))
            .child(content_area)
            .child(self.status_bar(&p, cx));
        if let Some((x, y)) = self.context_menu {
            let vp = window.viewport_size();
            let x = x.min(vp.width.as_f32() - 220.0).max(4.0);
            let y = y.min(vp.height.as_f32() - 340.0).max(4.0);
            root = root.child(self.context_menu_layer(x, y, cx));
        }
        if let Some(folder_menu) = self.folder_menu.clone() {
            let vp = window.viewport_size();
            let mut state = folder_menu;
            state.x = state.x.min(vp.width.as_f32() - 200.0).max(4.0);
            state.y = state.y.min(vp.height.as_f32() - 120.0).max(4.0);
            root = root.child(self.folder_menu_layer(state, cx));
        }
        if let Some(menu_state) = self.reading_menu {
            let vp = window.viewport_size();
            let x = menu_state.x.min(vp.width.as_f32() - 230.0).max(4.0);
            let y = menu_state.y.min(vp.height.as_f32() - 220.0).max(4.0);
            root = root.child(self.reading_menu_layer(x, y, menu_state.target, window, cx));
        }
        if self.pending_label.starts_with("Rotating key") {
            let snap = self
                .rotation_progress
                .as_ref()
                .map(|p| p.snapshot())
                .unwrap_or_default();
            let ratio = if snap.total_folders > 0 {
                (snap.done_folders as f32 / snap.total_folders as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let detail = if snap.rewrite {
                format!(
                    "Re-encrypting folders: {}/{} folders, {} message(s), {} / {} · {:.1}s{}",
                    snap.done_folders,
                    snap.total_folders,
                    snap.done_messages,
                    fmt_size(snap.done_bytes),
                    fmt_size(snap.total_bytes),
                    snap.elapsed_ms as f32 / 1000.0,
                    if snap.current_folder.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", snap.current_folder)
                    }
                )
            } else {
                format!(
                    "Rewrapping the data key with a fresh master key · {:.1}s",
                    snap.elapsed_ms as f32 / 1000.0
                )
            };
            root = root.child(
                div()
                    .id("rotating-key-overlay")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(p.surface.opacity(0.9))
                    .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_ev, _w, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_3()
                            .px(px(28.0))
                            .py(px(22.0))
                            .rounded_lg()
                            .bg(p.surface)
                            .border_1()
                            .border_color(p.border)
                            .shadow_2xl()
                            .child(Spinner::new().color(p.accent))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.fg)
                                    .child(if snap.rewrite {
                                        "Re-encrypting every folder"
                                    } else {
                                        "Rolling encryption key"
                                    }),
                            )
                            .child(
                                div()
                                    .w(px(420.0))
                                    .h(px(8.0))
                                    .rounded_full()
                                    .bg(p.soft)
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .h_full()
                                            .w(px(420.0 * ratio))
                                            .rounded_full()
                                            .bg(p.accent),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(snap.stage.clone()),
                            )
                            .child(
                                div()
                                    .w(px(420.0))
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(detail),
                            ),
                    ),
            );
        }
        root
    }
}

pub fn open_main_window(
    profile_dir: PathBuf,
    cx: &mut App,
    startup_rx: Option<Receiver<StartupData>>,
) {
    let saved_bounds = GuiSettings::load(&profile_dir).window_bounds;
    let bounds = saved_bounds
        .filter(|b| b[2] > 300.0 && b[3] > 240.0)
        .map(|b| Bounds::new(point(px(b[0]), px(b[1])), size(px(b[2]), px(b[3]))))
        .unwrap_or_else(|| Bounds::centered(None, size(px(1280.0), px(820.0)), cx));
    gpui_kit::open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(gpui::TitlebarOptions {
                title: Some(SharedString::from("Bloodbird")),
                ..TitleBar::title_bar_options()
            }),
            ..TitleBar::window_options()
        },
        cx,
        |window, cx| {
            cx.new(|cx| {
                let mut app = DesignApp::new(profile_dir, cx, startup_rx);
                app.init_inputs(window, cx);
                app
            })
        },
    )
    .detach_and_log_err(cx);
}

fn install_panic_log(profile_dir: &std::path::Path) {
    let dir = profile_dir.to_path_buf();
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic".to_string()
        };
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("panic.log"))
        {
            let _ = writeln!(f, "[{ts}] panic at {location}: {payload}");
            let _ = f.flush();
        }
        default(info);
    }));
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
    install_panic_log(&profile_dir);
    // Guard the GUI profile against a second simultaneous window/process
    // (two writers would race encrypted profile files and flag overlays).
    let _instance_lock = match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(profile_dir.join(".bloodbird-instance.lock"))
    {
        Ok(f) => match f.try_lock() {
            Ok(()) => Some(f),
            Err(std::fs::TryLockError::WouldBlock) => {
                // Another instance owns the profile; restore its window if
                // found and exit without starting a second writer.
                tray::focus_existing_window();
                return;
            }
            Err(_) => Some(f),
        },
        // If the lock file cannot be created (read-only profile), continue
        // without the guard rather than refusing to start.
        Err(_) => None,
    };
    let app = gpui_kit::application().with_assets(AppAssets);
    let early_settings = GuiSettings::load(&profile_dir);
    let early_store = Store::new(profile_dir.join("Mail"));
    early_store.set_encryption_mode(early_settings.encryption_mode());
    early_store.set_storage_format(early_settings.storage_format);
    let _ = early_store.init();
    let saved_folder = early_settings.selected_folder.trim();
    let preferred_folder = if saved_folder.is_empty() || saved_folder == FOLDER_INBOX {
        Profile::load(&profile_dir)
            .accounts
            .first()
            .map(|a| format!("{}/{}", a.folder_prefix(), FOLDER_INBOX))
            .unwrap_or_else(|| FOLDER_INBOX.to_string())
    } else {
        saved_folder.to_string()
    };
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
        // Stable identity for Windows toast notifications and their settings.
        cx.set_app_identity("Bloodbird.Mail", "Bloodbird");
        cx.on_system_notification_response(|response, cx| {
            if response.tag.starts_with("rustbird-") {
                tray::show_main_window();
                cx.activate(true);
            }
        });
        Theme::update(cx, |theme| {
            theme.primary = rgb(0x0060df).into();
            theme.button_primary = rgb(0x0060df).into();
            theme.button_primary_hover = rgb(0x0053c2).into();
            theme.button_primary_active = rgb(0x004bb0).into();
        });
        open_main_window(profile_dir, cx, Some(startup_rx));
        cx.activate(true);
    });
}
