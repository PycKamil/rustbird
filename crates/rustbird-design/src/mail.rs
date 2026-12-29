// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Mail tab: Thunderbird-style main toolbar, quick-filter bar, resizable
//! three-pane layout (folder pane, message list with columns/sort/threads,
//! reading pane).

use super::*;
use std::hash::{Hash, Hasher};

/// Empty tooltip view: hovering a link reports its URL to the status bar
/// instead of drawing a popup near the pointer.
struct LinkHoverTooltip;

impl Render for LinkHoverTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().w(px(0.0)).h(px(0.0))
    }
}

#[derive(Clone)]
pub enum MailRow {
    Thread { key: String, members: Vec<usize> },
    Message(usize),
}

/// Fingerprint of every input that determines the filtered/sorted row list.
#[derive(Clone, PartialEq, Eq)]
pub struct RowsKey {
    quick_key: String,
    quick_content_rev: u64,
    filter_unread: bool,
    filter_starred: bool,
    filter_attachments: bool,
    sort_key: SortKey,
    sort_asc: bool,
    threaded: bool,
    collapsed_hash: u64,
    metas_rev: u64,
}

fn hash_strings(set: &HashSet<String>) -> u64 {
    let mut acc = 0u64;
    for s in set {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        s.hash(&mut h);
        acc ^= h.finish();
    }
    acc
}

/// Ranking for quick-filter matches: 0 = subject/title match, 1 = other
/// header match, 2 = content/body-only match (None = no match).
fn contains_ci(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        return h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
    }
    haystack
        .to_lowercase()
        .contains(&needle_lower.to_lowercase())
}

pub fn quick_filter_rank(
    m: &MessageMeta,
    q_lower: &str,
    content_ids: Option<&HashSet<String>>,
) -> Option<u8> {
    if q_lower.is_empty() {
        return Some(0);
    }
    let subject_match = contains_ci(&m.subject, q_lower);
    if subject_match {
        return Some(0);
    }
    let header_match = contains_ci(&m.from, q_lower) || contains_ci(&m.to, q_lower);
    if header_match {
        return Some(1);
    }
    if content_ids.is_some_and(|ids| ids.contains(&m.id)) {
        return Some(2);
    }
    None
}

/// Selectable plain text for reading-pane/message-list metadata.
fn selectable_meta_text(id: String, text: &str, p: &Palette, cx: &App) -> gpui_base::TextView {
    gpui_base::TextView::html(
        gpui::ElementId::Name(SharedString::from(id)),
        SharedString::from(format!("<div>{}</div>", html_view::escape(text))),
    )
    .selectable(true)
    .style(
        gpui_base::TextViewStyle::from_theme(&gpui_base::Theme::global(cx))
            .with_foreground(p.fg)
            .with_muted_foreground(p.muted)
            .with_border(p.border)
            .with_link(p.accent),
    )
}

pub fn normalize_subject(s: &str) -> String {
    let mut t = s.trim().to_ascii_lowercase();
    loop {
        let mut changed = false;
        for prefix in ["re:", "fwd:", "fw:", "aw:", "sv:"] {
            if let Some(rest) = t.strip_prefix(prefix) {
                t = rest.trim_start().to_string();
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    if t.is_empty() {
        "(no subject)".to_string()
    } else {
        t
    }
}

impl DesignApp {
    pub fn mail_view(&mut self, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .bg(p.surface)
            .child(self.mail_toolbar(cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(if self.folder_collapsed {
                        self.folder_rail(cx)
                    } else {
                        self.folder_pane(cx)
                    })
                    .when(!self.folder_collapsed, |d| {
                        d.child(self.splitter(PaneKind::Folder, "split-folder", cx))
                    })
                    .child(self.message_list(cx))
                    .child(self.splitter(PaneKind::List, "split-list", cx))
                    .child(self.reading_pane(window, cx)),
            )
            .into_any_element()
    }

    fn splitter(
        &self,
        kind: PaneKind,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        let width = match kind {
            PaneKind::Folder => self.folder_width,
            PaneKind::List => self.list_width,
        };
        div()
            .id(id)
            .flex_none()
            .w(px(5.0))
            .h_full()
            .cursor_col_resize()
            .bg(p.border.opacity(0.35))
            .hover(|s| s.bg(p.accent.opacity(0.55)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |app, ev: &MouseDownEvent, _w, cx| {
                    app.drag = Some(PaneDrag {
                        kind,
                        start_x: ev.position.x.as_f32(),
                        start_width: width,
                    });
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .into_any_element()
    }

    pub fn mail_toolbar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let busy = self.pending.is_some();
        let has_account = !self.profile.accounts.is_empty();
        let has_msg = self.message.is_some();
        let flagged = self
            .message
            .as_ref()
            .map(|m| m.flags.contains(Flags::FLAGGED))
            .unwrap_or(false);
        let unread = self
            .message
            .as_ref()
            .map(|m| m.flags.is_unread())
            .unwrap_or(false);
        let in_junk = self
            .message
            .as_ref()
            .map(|m| special_folder(&m.folder) == Some(SpecialFolder::Junk))
            .unwrap_or(false);
        let (junk_label, junk_op) = if in_junk {
            ("Move back to Inbox", "notjunk")
        } else {
            ("Mark as Junk", "junk")
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.0))
            .px(px(6.0))
            .h(px(40.0))
            .flex_none()
            .bg(p.surface)
            .border_b_1()
            .border_color(p.border)
            .child(Self::action_button(
                "tb-get",
                KitIcon::RefreshCw,
                if busy { "Syncing..." } else { "Get Messages" },
                BtnStyle::Normal,
                !busy && has_account,
                cx,
                |app, cx| app.start_sync(cx, false),
            ))
            .child(Self::action_button(
                "tb-write",
                KitIcon::SquarePen,
                "Write",
                BtnStyle::Primary,
                has_account,
                cx,
                |app, cx| app.compose_new(cx),
            ))
            .child(
                div()
                    .w(px(1.0))
                    .h(px(24.0))
                    .flex_none()
                    .bg(p.border)
                    .mx(px(3.0)),
            )
            .child(self.icon_button(
                "tb-reply",
                KitIcon::Reply,
                "Reply (R)",
                has_msg,
                cx,
                |app, cx| app.compose_reply(false, cx),
            ))
            .child(self.icon_button(
                "tb-reply-all",
                KitIcon::ReplyAll,
                "Reply All",
                has_msg,
                cx,
                |app, cx| app.compose_reply(true, cx),
            ))
            .child(self.icon_button(
                "tb-forward",
                KitIcon::Forward,
                "Forward (F)",
                has_msg,
                cx,
                |app, cx| app.compose_forward(cx),
            ))
            .child(
                div()
                    .w(px(1.0))
                    .h(px(24.0))
                    .flex_none()
                    .bg(p.border)
                    .mx(px(3.0)),
            )
            .child(self.icon_button(
                "tb-archive",
                KitIcon::Archive,
                "Archive (A)",
                has_msg,
                cx,
                |app, cx| app.act_selected("archive", cx),
            ))
            .child(self.icon_button(
                "tb-delete",
                KitIcon::Trash,
                "Delete (Del)",
                has_msg,
                cx,
                |app, cx| app.act_selected("delete", cx),
            ))
            .child(self.icon_button(
                "tb-junk",
                KitIcon::MailWarning,
                junk_label,
                has_msg,
                cx,
                move |app, cx| {
                    if junk_op == "notjunk" {
                        app.move_back_to_inbox();
                    } else {
                        app.act_selected(junk_op, cx);
                    }
                },
            ))
            .child(self.icon_button(
                "tb-read",
                if unread {
                    KitIcon::Mail
                } else {
                    KitIcon::MailOpen
                },
                if unread { "Mark Read" } else { "Mark Unread" },
                has_msg,
                cx,
                |app, cx| app.act_selected("read", cx),
            ))
            .child(self.icon_button(
                "tb-star",
                if flagged {
                    KitIcon::Star
                } else {
                    KitIcon::StarOff
                },
                if flagged { "Remove Star" } else { "Star" },
                has_msg,
                cx,
                |app, cx| app.act_selected("flag", cx),
            ))
            .child(self.icon_button(
                "tb-move",
                KitIcon::Folder,
                "Move To...",
                has_msg,
                cx,
                |app, _cx| app.show_move_menu = true,
            ))
            .child(self.icon_button(
                "tb-rotate-key",
                if self.store.encryption_enabled() {
                    KitIcon::LockKeyhole
                } else {
                    KitIcon::LockOpen
                },
                if self.store.encryption_enabled() {
                    "Encryption on: roll store key (AES-256/AES-128)"
                } else {
                    "Encryption off: plain text storage"
                },
                !busy,
                cx,
                |app, cx| app.open_key_rotation_dialog(cx),
            ))
            .child(
                div()
                    .w(px(1.0))
                    .h(px(24.0))
                    .flex_none()
                    .bg(p.border)
                    .mx(px(3.0)),
            )
            .child(self.icon_button(
                "tb-quick-filter",
                KitIcon::ListFilter,
                "Quick Filter",
                true,
                cx,
                |app, _cx| app.show_quick_filter = !app.show_quick_filter,
            ))
            .into_any_element()
    }

    pub fn search_box(&self) -> gpui::AnyElement {
        match self.inputs.get(&FieldId::Search) {
            Some(state) => div()
                .id("global-search")
                .w_full()
                .h(px(24.0))
                .min_w_0()
                .overflow_hidden()
                // Keep the title bar's caption/drag hitbox from swallowing
                // clicks and drags inside the search box: text selection and
                // the clear X must stay client-area mouse events.
                .occlude()
                .child(
                    Input::new(state)
                        .small()
                        .prefix(
                            Icon::new(KitIcon::Search)
                                .size(px(13.0))
                                .text_color(gpui::hsla(0.0, 0.0, 0.5, 0.8)),
                        )
                        .cleanable(true),
                )
                .into_any_element(),
            None => div().id("global-search").into_any_element(),
        }
    }

    fn folder_row(
        &self,
        f: &FolderInfo,
        label: &str,
        depth: usize,
        selected: bool,
        account_key: &str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        let name = f.name.clone();
        let account_key = account_key.to_string();
        let click_account = account_key.clone();
        let mut row = div()
            .id(SharedString::from(format!(
                "folder-{}-{}",
                account_key, f.name
            )))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(7.0))
            .w_full()
            .min_w_0()
            .pl(px(24.0 + depth as f32 * 9.0))
            .pr(px(6.0))
            .h(px(22.0))
            .flex_none()
            .cursor_pointer()
            .on_click(cx.listener(move |app, _ev, _window, cx| {
                app.blur_fields();
                app.selected_account = Some(click_account.clone());
                app.select_folder_async(&name.clone(), cx);
                cx.notify();
            }))
            .child(
                Icon::new(folder_icon(&f.name))
                    .size(px(14.0))
                    .flex_none()
                    .text_color(if selected { p.accent } else { p.muted }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.0))
                    .font_weight(if selected || f.unread > 0 {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if selected { p.accent } else { p.fg })
                    .child(label.to_string()),
            );
        if f.unread > 0 {
            row = row.child(
                div()
                    .flex_none()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if selected { p.accent } else { p.muted })
                    .child(f.unread.to_string()),
            );
        }
        let menu_name = f.name.clone();
        if !is_all_accounts_folder(&f.name) {
            row = row.hover(|s| s.bg(p.hover)).on_mouse_down(
                MouseButton::Right,
                cx.listener(move |app, ev: &MouseDownEvent, _w, cx| {
                    app.blur_fields();
                    app.open_folder_menu_at(
                        ev.position.x.as_f32(),
                        ev.position.y.as_f32(),
                        menu_name.clone(),
                    );
                    cx.stop_propagation();
                    cx.notify();
                }),
            );
        } else {
            row = row.hover(|s| s.bg(p.hover));
        }
        row.into_any_element()
    }

    fn account_row(
        &self,
        acc: &Account,
        collapsed: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let id = acc.id.clone();
        div()
            .id(SharedString::from(format!("account-{}", acc.id)))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .w_full()
            .min_w_0()
            .pl(px(4.0))
            .pr(px(6.0))
            .h(px(24.0))
            .flex_none()
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .on_click(cx.listener(move |app, _ev, _w, cx| {
                app.selected_account = Some(id.clone());
                if !app.collapsed_accounts.remove(&id) {
                    app.collapsed_accounts.insert(id.clone());
                }
                cx.notify();
            }))
            .child(
                Icon::new(if collapsed {
                    KitIcon::ChevronRight
                } else {
                    KitIcon::ChevronDown
                })
                .size(px(12.0))
                .flex_none()
                .text_color(p.muted),
            )
            .child(
                Icon::new(KitIcon::User)
                    .size(px(13.0))
                    .flex_none()
                    .text_color(p.muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child(acc.email.clone()),
            )
            .child({
                let auth = rustbird_app::accounts::account_auth_state(&self.profile_dir, acc);
                let err = self.sync_errors.get(&acc.id).cloned();
                let detail = wrap_tooltip_text(&match &err {
                    Some(e) => format!("{} sync failed: {} (click to fix)", acc.email, e),
                    None => format!(
                        "{}: {} - {} (click to fix)",
                        acc.email,
                        auth.label(),
                        auth.detail()
                    ),
                });
                let problem_id = acc.id.clone();
                if err.is_some() {
                    div()
                        .id(SharedString::from(format!("acc-sync-err-{}", acc.id)))
                        .flex_none()
                        .cursor_pointer()
                        .tooltip(move |window, cx| Tooltip::new(detail.clone()).build(window, cx))
                        .on_click(cx.listener(move |app, _ev, _w, cx| {
                            cx.stop_propagation();
                            app.open_account_problem(Some(&problem_id), cx);
                        }))
                        .child(
                            Icon::new(KitIcon::TriangleAlert)
                                .size(px(12.0))
                                .text_color(p.danger),
                        )
                        .into_any_element()
                } else if auth == rustbird_app::accounts::AuthState::Ok {
                    // Don't label working accounts: no status mark at all.
                    div().into_any_element()
                } else {
                    div()
                        .id(SharedString::from(format!("acc-auth-dot-{}", acc.id)))
                        .flex_none()
                        .cursor_pointer()
                        .tooltip(move |window, cx| Tooltip::new(detail.clone()).build(window, cx))
                        .on_click(cx.listener(move |app, _ev, _w, cx| {
                            cx.stop_propagation();
                            app.open_account_problem(Some(&problem_id), cx);
                        }))
                        .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(p.danger))
                        .into_any_element()
                }
            })
            .into_any_element()
    }

    fn all_accounts_row(
        &self,
        collapsed: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let id = ALL_ACCOUNTS_ID.to_string();
        let unread: usize = self
            .folders
            .iter()
            .filter(|f| f.name.contains('/'))
            .filter(|f| special_folder(&f.name) == Some(SpecialFolder::Inbox))
            .map(|f| f.unread)
            .sum();
        let mut row = div()
            .id("account-all-accounts")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .w_full()
            .min_w_0()
            .pl(px(4.0))
            .pr(px(6.0))
            .h(px(24.0))
            .flex_none()
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .on_click(cx.listener(move |app, _ev, _w, cx| {
                app.selected_account = Some(id.clone());
                if !app.collapsed_accounts.remove(&id) {
                    app.collapsed_accounts.insert(id.clone());
                }
                cx.notify();
            }))
            .child(
                Icon::new(if collapsed {
                    KitIcon::ChevronRight
                } else {
                    KitIcon::ChevronDown
                })
                .size(px(12.0))
                .flex_none()
                .text_color(p.muted),
            )
            .child(
                Icon::new(KitIcon::Users)
                    .size(px(13.0))
                    .flex_none()
                    .text_color(p.accent),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if self.selected_account_is_all() {
                        p.accent
                    } else {
                        p.fg
                    })
                    .child("All accounts"),
            );
        if unread > 0 {
            row = row.child(
                div()
                    .flex_none()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.muted)
                    .child(unread.to_string()),
            );
        }
        row.into_any_element()
    }

    fn all_accounts_folders_row(
        &self,
        open: bool,
        count: usize,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        div()
            .id("account-all-accounts-folders")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .w_full()
            .min_w_0()
            .pl(px(24.0))
            .pr(px(6.0))
            .h(px(22.0))
            .flex_none()
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .on_click(cx.listener(|app, _ev, _w, cx| {
                app.all_accounts_folders_open = !app.all_accounts_folders_open;
                cx.notify();
            }))
            .child(
                Icon::new(if open {
                    KitIcon::ChevronDown
                } else {
                    KitIcon::ChevronRight
                })
                .size(px(11.0))
                .flex_none()
                .text_color(p.muted),
            )
            .child(
                Icon::new(KitIcon::Folder)
                    .size(px(14.0))
                    .flex_none()
                    .text_color(p.muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.fg)
                    .child("Folders"),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(11.0))
                    .text_color(p.muted)
                    .child(count.to_string()),
            )
            .into_any_element()
    }

    fn all_accounts_custom_parts(&self, actual: &str) -> (String, Option<String>) {
        if let Some(acc) = self.account_for_folder(actual) {
            let prefix = acc.folder_prefix();
            let remainder = strip_account_prefix(actual, &prefix);
            return (remainder.to_string(), Some(acc.email.clone()));
        }
        if let Some(rest) = actual.strip_prefix("local_folders/") {
            return (rest.to_string(), Some("Local Folders".to_string()));
        }
        (actual.to_string(), None)
    }

    pub fn all_accounts_custom_label(&self, actual: &str) -> String {
        let (folder, email) = self.all_accounts_custom_parts(actual);
        let Some(email) = email else {
            return folder;
        };
        let duplicate = self
            .folders
            .iter()
            .filter(|f| special_folder(&f.name).is_none())
            .filter(|f| {
                let (other, _) = self.all_accounts_custom_parts(&f.name);
                other.eq_ignore_ascii_case(&folder)
            })
            .count()
            > 1;
        if duplicate {
            format!("{}({})", folder, email)
        } else {
            folder
        }
    }

    fn group_header(&self, p: &Palette, icon: KitIcon, title: &str, sub: &str) -> gpui::AnyElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .px(px(6.0))
            .pt(px(6.0))
            .pb(px(2.0))
            .child(Icon::new(icon).size(px(12.0)).text_color(p.muted))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.muted)
                            .child(title.to_string()),
                    )
                    .when(!sub.is_empty(), |d| {
                        d.child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(p.faint)
                                .child(sub.to_string()),
                        )
                    }),
            )
            .into_any_element()
    }

    pub fn folder_pane(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        let specials = [
            FOLDER_INBOX,
            FOLDER_SENT,
            FOLDER_DRAFTS,
            FOLDER_JUNK,
            FOLDER_TRASH,
            FOLDER_ARCHIVE,
            FOLDER_OUTBOX,
        ];
        let sort_folders = |list: &mut Vec<&FolderInfo>| {
            list.sort_by(|a, b| {
                let rank = |f: &FolderInfo| {
                    let sp = special_folder(&f.name);
                    let r = specials
                        .iter()
                        .position(|s| special_folder(s) == sp)
                        .unwrap_or(specials.len());
                    (r, f.name.to_ascii_lowercase())
                };
                rank(a).cmp(&rank(b))
            });
        };
        let mut used: HashSet<String> = HashSet::new();
        let hide_empty_specials = !self.profile.accounts.is_empty();
        if self.all_accounts_enabled() {
            let collapsed = self.collapsed_accounts.contains(ALL_ACCOUNTS_ID);
            rows.push(self.all_accounts_row(collapsed, &p, cx));
            if !collapsed {
                for sp in ALL_ACCOUNTS_SPECIALS {
                    let Some(sp_folder) = special_folder(sp) else {
                        continue;
                    };
                    let Some(virtual_name) = all_accounts_merged_folder(sp_folder) else {
                        continue;
                    };
                    if !self.folder_is_available(&virtual_name) {
                        continue;
                    }
                    let Some(info) = self.folder_info_for(&virtual_name) else {
                        continue;
                    };
                    let selected =
                        self.selected_search.is_none() && virtual_name == self.selected_folder;
                    rows.push(self.folder_row(
                        &info,
                        folder_leaf(&virtual_name),
                        0,
                        selected,
                        ALL_ACCOUNTS_ID,
                        cx,
                    ));
                }
                let mut custom: Vec<&FolderInfo> = self
                    .folders
                    .iter()
                    .filter(|f| special_folder(&f.name).is_none())
                    .collect();
                if !custom.is_empty() {
                    custom.sort_by(|a, b| {
                        self.all_accounts_custom_label(&a.name)
                            .to_ascii_lowercase()
                            .cmp(&self.all_accounts_custom_label(&b.name).to_ascii_lowercase())
                    });
                    let open = self.all_accounts_folders_open;
                    rows.push(self.all_accounts_folders_row(open, custom.len(), &p, cx));
                    if open {
                        for f in custom {
                            let virtual_name = all_accounts_custom_virtual(&f.name);
                            let info = FolderInfo {
                                name: virtual_name.clone(),
                                unread: f.unread,
                                total: f.total,
                            };
                            let label = self.all_accounts_custom_label(&f.name);
                            let selected = self.selected_search.is_none()
                                && virtual_name == self.selected_folder;
                            rows.push(self.folder_row(
                                &info,
                                &label,
                                1,
                                selected,
                                ALL_ACCOUNTS_ID,
                                cx,
                            ));
                        }
                    }
                }
            }
        }
        for acc in &self.profile.accounts {
            let prefix = acc.folder_prefix();
            let collapsed = self.collapsed_accounts.contains(&acc.id);
            rows.push(self.account_row(acc, collapsed, &p, cx));
            if collapsed {
                continue;
            }
            let prefix_slash = format!("{}/", prefix);
            let mut mine: Vec<&FolderInfo> = self
                .folders
                .iter()
                .filter(|f| f.name.starts_with(&prefix_slash))
                .collect();
            sort_folders(&mut mine);
            for f in mine {
                used.insert(f.name.clone());
                let remainder = strip_account_prefix(&f.name, &prefix);
                let depth = remainder.matches('/').count();
                let label = folder_leaf(remainder);
                let selected = self.selected_search.is_none() && f.name == self.selected_folder;
                rows.push(self.folder_row(f, label, depth, selected, &acc.id, cx));
            }
        }
        // Local Folders and any unprefixed legacy folders get their own
        // groups after the accounts.
        let local_prefix = "local_folders/";
        let mut local: Vec<&FolderInfo> = self
            .folders
            .iter()
            .filter(|f| {
                f.name.starts_with(local_prefix)
                    && !(hide_empty_specials && f.total == 0 && special_folder(&f.name).is_some())
            })
            .collect();
        sort_folders(&mut local);
        if !local.is_empty() {
            rows.push(self.group_header(&p, KitIcon::Folder, "LOCAL FOLDERS", ""));
            for f in local {
                used.insert(f.name.clone());
                let remainder = strip_account_prefix(&f.name, "local_folders");
                let depth = remainder.matches('/').count();
                let label = folder_leaf(remainder);
                let selected = self.selected_search.is_none() && f.name == self.selected_folder;
                rows.push(self.folder_row(f, label, depth, selected, "local_folders", cx));
            }
        }
        let mut others: Vec<&FolderInfo> = self
            .folders
            .iter()
            .filter(|f| {
                !used.contains(&f.name)
                    && !f.name.starts_with(local_prefix)
                    && !(hide_empty_specials && f.total == 0 && special_folder(&f.name).is_some())
            })
            .collect();
        sort_folders(&mut others);
        if !others.is_empty() {
            rows.push(self.group_header(&p, KitIcon::Folder, "OTHER FOLDERS", ""));
            for f in others {
                let depth = f.name.matches('/').count();
                let label = folder_leaf(&f.name);
                let selected = self.selected_search.is_none() && f.name == self.selected_folder;
                rows.push(self.folder_row(f, label, depth, selected, "other", cx));
            }
        }
        if self.folders.is_empty() && self.startup_rx.is_none() {
            rows.push(
                div()
                    .px(px(10.0))
                    .text_size(px(11.0))
                    .text_color(p.muted)
                    .child("No folders yet")
                    .into_any_element(),
            );
        }
        if !self.saved_searches.searches.is_empty() {
            rows.push(self.group_header(&p, KitIcon::Bookmark, "SAVED SEARCHES", ""));
            for s in &self.saved_searches.searches {
                let selected = self.selected_search.as_deref() == Some(s.id.as_str());
                let id = s.id.clone();
                let del_id = s.id.clone();
                let mut row = div()
                    .id(SharedString::from(format!("vsearch-{}", s.id)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(7.0))
                    .w_full()
                    .min_w_0()
                    .pl(px(24.0))
                    .pr(px(6.0))
                    .h(px(24.0))
                    .flex_none()
                    .cursor_pointer()
                    .on_click(cx.listener(move |app, _ev, _window, cx| {
                        app.blur_fields();
                        app.select_saved_search(&id.clone(), cx);
                        cx.notify();
                    }))
                    .child(
                        Icon::new(KitIcon::FolderSearch)
                            .size(px(14.0))
                            .flex_none()
                            .text_color(if selected { p.accent } else { p.muted }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.0))
                            .font_weight(if selected {
                                FontWeight::MEDIUM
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
                            .w(px(18.0))
                            .h(px(18.0))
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
                if selected {
                    row = row.bg(p.accent.opacity(0.14));
                } else {
                    row = row.hover(|st| st.bg(p.hover));
                }
                rows.push(row.into_any_element());
            }
        }
        let mut pane = div()
            .flex()
            .flex_col()
            .w(px(self.folder_width))
            .flex_none()
            .h_full()
            .bg(p.sidebar)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(6.0))
                    .h(px(22.0))
                    .flex_none()
                    .border_b_1()
                    .border_color(p.border)
                    .child(div().flex_1())
                    .child(self.icon_button_compact(
                        "folder-collapse",
                        KitIcon::ChevronLeft,
                        "Minimize folders",
                        true,
                        cx,
                        |app, _cx| app.folder_collapsed = true,
                    ))
                    .child(self.icon_button_compact(
                        "new-folder-toggle",
                        KitIcon::Plus,
                        "New Folder",
                        true,
                        cx,
                        |app, _cx| {
                            app.folder_rename_target = None;
                            app.show_new_folder = !app.show_new_folder;
                            if app.show_new_folder {
                                app.focus_request = Some(FieldId::NewFolder);
                            }
                        },
                    )),
            );
        if self.show_new_folder {
            let input = match self.inputs.get(&FieldId::NewFolder) {
                Some(state) => div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(state).cleanable(true))
                    .into_any_element(),
                None => div().into_any_element(),
            };
            pane = pane.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(8.0))
                    .py(px(6.0))
                    .flex_none()
                    .child(input)
                    .child(self.icon_button_compact(
                        "new-folder-create",
                        KitIcon::Check,
                        if self.folder_rename_target.is_some() {
                            "Rename folder"
                        } else {
                            "Create folder"
                        },
                        true,
                        cx,
                        |app, _cx| app.create_folder_from_input(),
                    ))
                    .child(self.icon_button_compact(
                        "new-folder-cancel",
                        KitIcon::X,
                        "Cancel",
                        true,
                        cx,
                        |app, _cx| {
                            app.show_new_folder = false;
                            app.folder_rename_target = None;
                            app.new_folder_name.clear();
                        },
                    )),
            );
        }
        pane.child(
            div()
                .id("folder-scroll")
                .track_scroll(&self.folder_scroll)
                .overflow_y_scroll()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(px(1.0))
                .px(px(0.0))
                .py(px(3.0))
                .children(rows),
        )
        .into_any_element()
    }

    pub fn folder_rail(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let mut col = div()
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .w(px(48.0))
            .flex_none()
            .h_full()
            .bg(p.sidebar)
            .border_r_1()
            .border_color(p.border)
            .py(px(6.0))
            .child(self.icon_button(
                "folder-expand",
                KitIcon::ChevronRight,
                "Show folders",
                true,
                cx,
                |app, _cx| app.folder_collapsed = false,
            ));
        let specials = [
            FOLDER_INBOX,
            FOLDER_SENT,
            FOLDER_DRAFTS,
            FOLDER_JUNK,
            FOLDER_TRASH,
            FOLDER_ARCHIVE,
            FOLDER_OUTBOX,
        ];
        let mut rail_entries: Vec<(String, KitIcon)> = Vec::new();
        if self.selected_account_is_all() {
            for sp in ALL_ACCOUNTS_SPECIALS {
                if let Some(sp_folder) = special_folder(sp) {
                    if let Some(virtual_name) = all_accounts_merged_folder(sp_folder) {
                        if self.folder_is_available(&virtual_name) {
                            rail_entries.push((virtual_name, folder_icon(sp)));
                        }
                    }
                }
            }
        } else {
            let rail_prefix = self.selected_account_prefix();
            for sp in specials {
                let found = rail_prefix
                    .as_deref()
                    .and_then(|prefix| {
                        self.folders.iter().find(|f| {
                            f.name.starts_with(&format!("{}/", prefix))
                                && special_folder(&f.name) == special_folder(sp)
                        })
                    })
                    .or_else(|| {
                        self.folders
                            .iter()
                            .find(|f| special_folder(&f.name) == special_folder(sp))
                    });
                if let Some(f) = found {
                    rail_entries.push((f.name.clone(), folder_icon(&f.name)));
                }
            }
        }
        for (name, icon) in rail_entries {
            let selected = self.selected_search.is_none() && name == self.selected_folder;
            col = col.child(
                div()
                    .id(SharedString::from(format!("rail-{}", name)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(36.0))
                    .h(px(34.0))
                    .flex_none()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |d| d.bg(p.accent.opacity(0.14)))
                    .when(!selected, |d| d.hover(|s| s.bg(p.hover)))
                    .on_click(cx.listener(move |app, _ev, _w, cx| {
                        app.blur_fields();
                        app.select_folder_async(&name.clone(), cx);
                        cx.notify();
                    }))
                    .child(Icon::new(icon).size(px(16.0)).text_color(if selected {
                        p.accent
                    } else {
                        p.muted
                    })),
            );
        }
        col.into_any_element()
    }

    pub fn visible_rows(&mut self) -> Arc<Vec<MailRow>> {
        let q = self.quick_filter.trim().to_ascii_lowercase();
        let quick_key = format!(
            "{}\u{0}{}\u{0}{}",
            self.selected_folder,
            self.selected_search.as_deref().unwrap_or(""),
            q
        );
        let cache_key = RowsKey {
            quick_key: quick_key.clone(),
            quick_content_rev: self.quick_content_rev,
            filter_unread: self.filter_unread,
            filter_starred: self.filter_starred,
            filter_attachments: self.filter_attachments,
            sort_key: self.sort_key,
            sort_asc: self.sort_asc,
            threaded: self.threaded,
            collapsed_hash: hash_strings(&self.collapsed_threads),
            metas_rev: self.metas_rev,
        };
        if let Some((key, rows)) = &self.rows_cache {
            if *key == cache_key {
                return Arc::clone(rows);
            }
        }
        let content_ids = if q.is_empty() || self.quick_content_key != quick_key {
            None
        } else {
            Some(&self.quick_content_ids)
        };
        let mut ranked: Vec<(usize, u8)> = Vec::new();
        for (i, m) in self.metas.iter().enumerate() {
            if self.filter_unread && !m.is_unread() {
                continue;
            }
            if self.filter_starred && !m.flags.contains(Flags::FLAGGED) {
                continue;
            }
            if self.filter_attachments && !m.has_attachments {
                continue;
            }
            if let Some(rank) = quick_filter_rank(m, &q, content_ids) {
                ranked.push((i, rank));
            }
        }
        let asc = self.sort_asc;
        let key = self.sort_key;
        let indices: Vec<usize> = match key {
            SortKey::From | SortKey::Subject => {
                let lowered: Vec<(usize, u8, String)> = ranked
                    .iter()
                    .map(|&(i, r)| {
                        let text = if key == SortKey::From {
                            self.metas[i].from.to_ascii_lowercase()
                        } else {
                            self.metas[i].subject.to_ascii_lowercase()
                        };
                        (i, r, text)
                    })
                    .collect();
                let mut lowered = lowered;
                lowered.sort_by(|a, b| {
                    let ord = a.2.cmp(&b.2);
                    a.1.cmp(&b.1).then(if asc { ord } else { ord.reverse() })
                });
                lowered.into_iter().map(|(i, _, _)| i).collect()
            }
            _ => {
                ranked.sort_by(|&(a, ra), &(b, rb)| {
                    let ma = &self.metas[a];
                    let mb = &self.metas[b];
                    let ord = match key {
                        SortKey::Date => ma.effective_date().cmp(&mb.effective_date()),
                        SortKey::Size => ma.size.cmp(&mb.size),
                        SortKey::Read => ma.is_unread().cmp(&mb.is_unread()),
                        SortKey::Star => ma
                            .flags
                            .contains(Flags::FLAGGED)
                            .cmp(&mb.flags.contains(Flags::FLAGGED)),
                        SortKey::From | SortKey::Subject => std::cmp::Ordering::Equal,
                    };
                    let ord = if asc { ord } else { ord.reverse() };
                    ra.cmp(&rb).then(ord)
                });
                ranked.into_iter().map(|(i, _)| i).collect()
            }
        };
        let rows: Vec<MailRow> = if !self.threaded {
            indices.into_iter().map(MailRow::Message).collect()
        } else {
            let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
            let mut pos: HashMap<String, usize> = HashMap::new();
            for idx in indices {
                let key = normalize_subject(&self.metas[idx].subject);
                match pos.get(&key) {
                    Some(&p) => groups[p].1.push(idx),
                    None => {
                        pos.insert(key.clone(), groups.len());
                        groups.push((key, vec![idx]));
                    }
                }
            }
            groups.sort_by(|a, b| {
                let da =
                    a.1.iter()
                        .map(|&i| self.metas[i].effective_date())
                        .max()
                        .unwrap_or(0);
                let db =
                    b.1.iter()
                        .map(|&i| self.metas[i].effective_date())
                        .max()
                        .unwrap_or(0);
                db.cmp(&da)
            });
            let mut out = Vec::new();
            for (key, members) in groups {
                if members.len() > 1 {
                    let collapsed = self.collapsed_threads.contains(&key);
                    out.push(MailRow::Thread {
                        key: key.clone(),
                        members: members.clone(),
                    });
                    if !collapsed {
                        out.extend(members.into_iter().map(MailRow::Message));
                    }
                } else {
                    out.extend(members.into_iter().map(MailRow::Message));
                }
            }
            out
        };
        let rows = Arc::new(rows);
        self.rows_cache = Some((cache_key, Arc::clone(&rows)));
        rows
    }

    pub fn col_width(&self, key: SortKey) -> f32 {
        match key {
            SortKey::From => self.col_from,
            SortKey::Subject => {
                // Subject absorbs any spare width so the table always fills
                // the message-list pane without horizontal scrolling.
                let fixed = 68.0
                    + self.col_from
                    + self.col_date
                    + if self.settings.show_size_column {
                        self.col_size
                    } else {
                        0.0
                    };
                (self.list_width - fixed).max(self.col_subject).max(120.0)
            }
            SortKey::Date => self.col_date,
            SortKey::Size => self.col_size,
            _ => 100.0,
        }
    }

    pub fn set_col_width(&mut self, key: SortKey, width: f32) {
        let w = width.clamp(40.0, 600.0);
        match key {
            SortKey::From => self.col_from = w,
            SortKey::Subject => self.col_subject = w,
            SortKey::Date => self.col_date = w,
            SortKey::Size => self.col_size = w,
            _ => {}
        }
    }

    /// Auto-fit a column to the visible folder's content (double-click on a
    /// column divider). Bounded so one giant subject cannot eat the pane.
    pub fn auto_fit_column(&mut self, key: SortKey) {
        let width = match key {
            SortKey::From => self
                .metas
                .iter()
                .map(|m| {
                    let shown = if m.from.is_empty() {
                        "(no sender)".to_string()
                    } else {
                        m.from.clone()
                    };
                    shown.chars().count() as f32 * 6.8 + 26.0
                })
                .fold(110.0_f32, f32::max),
            SortKey::Subject => self
                .metas
                .iter()
                .map(|m| {
                    let shown = if m.subject.is_empty() {
                        "(no subject)".to_string()
                    } else {
                        m.subject.clone()
                    };
                    shown.chars().count() as f32 * 6.5 + 30.0
                })
                .fold(150.0_f32, f32::max),
            SortKey::Date => self
                .metas
                .iter()
                .map(|m| {
                    let d =
                        rustbird_mime::format_date(m.date.unwrap_or_else(|| m.effective_date()));
                    d.chars().count() as f32 * 6.5 + 22.0
                })
                .fold(76.0_f32, f32::max),
            SortKey::Size => self
                .metas
                .iter()
                .map(|m| fmt_size(m.size).chars().count() as f32 * 6.5 + 24.0)
                .fold(64.0_f32, f32::max),
            _ => return,
        };
        let width = width.clamp(50.0, 520.0);
        self.set_col_width(key, width);
        self.persist_layout();
    }

    fn sort_header(&self, label: &str, key: SortKey, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let active = self.sort_key == key;
        let arrow = if active {
            if self.sort_asc {
                Some(KitIcon::ArrowUp)
            } else {
                Some(KitIcon::ArrowDown)
            }
        } else {
            None
        };
        let width = self.col_width(key);
        let right_align = key == SortKey::Size;
        let mut inner = div()
            .id(SharedString::from(format!("col-{:?}", key)))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.0))
            .h_full()
            .flex_1()
            .min_w_0()
            .px(px(4.0))
            .cursor_pointer()
            .text_xs()
            .font_weight(if active {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .text_color(if active { p.fg } else { p.muted })
            .when(right_align, |d| d.justify_end())
            .hover(|s| s.bg(p.hover))
            .on_click(cx.listener(move |app, _ev, _w, cx| {
                if app.sort_key == key {
                    app.sort_asc = !app.sort_asc;
                } else {
                    app.sort_key = key;
                    app.sort_asc = key != SortKey::Date;
                }
                app.persist_layout();
                cx.notify();
            }))
            .child(div().truncate().child(label.to_string()));
        if let Some(icon) = arrow {
            inner = inner.child(Icon::new(icon).size(px(11.0)).text_color(p.accent));
        }
        div()
            .relative()
            .flex()
            .flex_row()
            .items_center()
            .h_full()
            .w(px(width))
            .flex_none()
            .child(inner)
            .child(
                div()
                    .id(SharedString::from(format!("col-resize-{:?}", key)))
                    .absolute()
                    .right(px(-2.0))
                    .top(px(0.0))
                    .w(px(5.0))
                    .h_full()
                    .cursor(gpui::CursorStyle::ResizeLeftRight)
                    .hover(|s| s.bg(p.accent.opacity(0.4)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |app, ev: &MouseDownEvent, _w, cx| {
                            cx.stop_propagation();
                            if ev.click_count >= 2 {
                                app.auto_fit_column(key);
                                cx.notify();
                                return;
                            }
                            app.col_drag = Some((key, ev.position.x.as_f32(), width));
                            cx.notify();
                        }),
                    ),
            )
            .into_any_element()
    }

    fn quick_filter_bar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let input = match self.inputs.get(&FieldId::QuickFilter) {
            Some(state) => div()
                .w(px(160.0))
                .h(px(24.0))
                .min_w_0()
                .overflow_hidden()
                .flex_none()
                .child(
                    Input::new(state)
                        .small()
                        .prefix(
                            Icon::new(KitIcon::ListFilter)
                                .size(px(12.0))
                                .text_color(p.muted),
                        )
                        .cleanable(true),
                )
                .into_any_element(),
            None => div().into_any_element(),
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.0))
            .px(px(6.0))
            .h(px(30.0))
            .flex_none()
            .overflow_hidden()
            .border_b_1()
            .border_color(p.border)
            .child(input)
            .child(
                self.chip("qf-unread", "Unread", self.filter_unread, cx, |app, _cx| {
                    app.filter_unread = !app.filter_unread;
                }),
            )
            .child(self.chip(
                "qf-starred",
                "Starred",
                self.filter_starred,
                cx,
                |app, _cx| {
                    app.filter_starred = !app.filter_starred;
                },
            ))
            .child(self.chip(
                "qf-attach",
                "Attachments",
                self.filter_attachments,
                cx,
                |app, _cx| {
                    app.filter_attachments = !app.filter_attachments;
                },
            ))
            .child(
                self.chip("qf-threads", "Threads", self.threaded, cx, |app, _cx| {
                    app.threaded = !app.threaded;
                    app.persist_layout();
                }),
            )
            .into_any_element()
    }

    fn mail_row(&self, row: &MailRow, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        match row {
            MailRow::Thread { key, members } => {
                let unread = members
                    .iter()
                    .filter(|&&i| self.metas[i].is_unread())
                    .count();
                let latest = members
                    .iter()
                    .map(|&i| &self.metas[i])
                    .max_by_key(|m| m.effective_date());
                let subject = latest
                    .map(|m| {
                        if m.subject.is_empty() {
                            "(no subject)".to_string()
                        } else {
                            m.subject.clone()
                        }
                    })
                    .unwrap_or_default();
                let collapsed = self.collapsed_threads.contains(key);
                let key_toggle = key.clone();
                div()
                    .id(SharedString::from(format!("thread-{}", key)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(24.0))
                    .px(px(6.0))
                    .flex_none()
                    .bg(p.soft.opacity(0.5))
                    .border_b_1()
                    .border_color(p.border.opacity(0.5))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(move |app, _ev, _w, cx| {
                        if !app.collapsed_threads.remove(&key_toggle) {
                            app.collapsed_threads.insert(key_toggle.clone());
                        }
                        app.persist_layout();
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if collapsed {
                            KitIcon::ChevronRight
                        } else {
                            KitIcon::ChevronDown
                        })
                        .size(px(14.0))
                        .text_color(p.muted),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(px(5.0))
                            .rounded_full()
                            .bg(if unread > 0 { p.accent } else { p.soft })
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if unread > 0 { p.accent_fg } else { p.muted })
                            .child(members.len().to_string()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(if unread > 0 {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(p.fg)
                            .child(subject),
                    )
                    .when(unread > 0, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(p.accent)
                                .child(format!("{} unread", unread)),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!("{} messages", members.len())),
                    )
                    .into_any_element()
            }
            MailRow::Message(idx) => {
                let m = &self.metas[*idx];
                let selected = self.selected_id.as_deref() == Some(m.id.as_str());
                let multi_sel = self.multi_selected.contains(&m.id);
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
                let date_label = match self.settings.date_format {
                    DateFormat::Dmy => date_dmy(m.date.or(m.internal_date)),
                    DateFormat::Friendly => date_friendly(m.date.or(m.internal_date)),
                };
                let subject = if m.subject.is_empty() {
                    "(no subject)".to_string()
                } else {
                    m.subject.clone()
                };
                let id_clone = m.id.clone();
                let flag_id = m.id.clone();
                let ctx_id = m.id.clone();
                let subject_w = self.col_width(SortKey::Subject);
                let mut row = div()
                    .id(SharedString::from(format!("msg-{}", m.id)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .h(px(24.0))
                    .px(px(6.0))
                    .flex_none()
                    .border_b_1()
                    .border_color(p.border.opacity(0.35))
                    .cursor_pointer()
                    .on_click(cx.listener(move |app, ev: &ClickEvent, _window, cx| {
                        app.handle_message_click(&id_clone, ev.modifiers(), cx);
                        cx.notify();
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |app, ev: &MouseDownEvent, _window, cx| {
                            app.blur_fields();
                            app.multi_selected.clear();
                            app.selection_anchor = Some(ctx_id.clone());
                            app.select_message_async(&ctx_id, cx);
                            app.open_message_menu_at(
                                ev.position.x.as_f32(),
                                ev.position.y.as_f32(),
                            );
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("star-{}", m.id)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(20.0))
                            .flex_none()
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |app, _ev, _w, cx| {
                                    cx.stop_propagation();
                                    app.selected_id = Some(flag_id.clone());
                                    app.multi_selected.clear();
                                    app.selection_anchor = Some(flag_id.clone());
                                    app.act_selected("flag", cx);
                                    cx.notify();
                                }),
                            )
                            .child(
                                Icon::new(if flagged {
                                    KitIcon::Star
                                } else {
                                    KitIcon::StarOff
                                })
                                .size(px(13.0))
                                .text_color(if flagged {
                                    rgb(0xf59e0b).into()
                                } else {
                                    p.faint
                                }),
                            ),
                    )
                    .child(
                        div()
                            .w(px(16.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .w(px(7.0))
                                    .h(px(7.0))
                                    .rounded_full()
                                    .when(unread, |d| d.bg(p.accent)),
                            ),
                    )
                    .child(
                        div()
                            .w(px(self.col_from))
                            .flex_none()
                            .px(px(4.0))
                            .truncate()
                            .text_sm()
                            .font_weight(if unread {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(p.fg)
                            .child(who),
                    )
                    .child(
                        div()
                            .w(px(subject_w))
                            .flex_none()
                            .min_w_0()
                            .px(px(4.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(if unread {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if unread { p.fg } else { p.muted })
                                    .child(subject),
                            )
                            .when(m.has_attachments, |d| {
                                d.child(
                                    Icon::new(KitIcon::Paperclip)
                                        .size(px(12.0))
                                        .text_color(p.muted),
                                )
                            }),
                    )
                    .child(
                        div()
                            .w(px(self.col_date))
                            .flex_none()
                            .px(px(4.0))
                            .truncate()
                            .text_xs()
                            .text_color(if unread { p.accent } else { p.muted })
                            .child(date_label),
                    )
                    .when(self.settings.show_size_column, |d| {
                        d.child(
                            div()
                                .w(px(self.col_size))
                                .flex_none()
                                .min_w_0()
                                .px(px(4.0))
                                .truncate()
                                .text_right()
                                .text_xs()
                                .text_color(p.muted)
                                .child(fmt_size(m.size)),
                        )
                    });
                if multi_sel || selected {
                    row = row.bg(p.accent.opacity(if multi_sel { 0.24 } else { 0.14 }));
                } else {
                    row = row.hover(|s| s.bg(p.hover));
                }
                row.into_any_element()
            }
        }
    }

    fn loading_placeholder(&self, searching: bool, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let title = if searching {
            "Searching all accounts..."
        } else {
            "Loading messages..."
        };
        let sub = if searching {
            "Inbox, Sent, Drafts, Trash and custom folders in every account."
        } else {
            "Reading the folder store."
        };
        let mut col = div().flex().flex_col().gap_2().p(px(10.0)).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px(px(4.0))
                .py(px(4.0))
                .flex_none()
                .child(Spinner::new().small().color(p.accent))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.fg)
                                .child(title.to_string()),
                        )
                        .child(div().text_xs().text_color(p.muted).child(sub.to_string())),
                ),
        );
        let widths = [96.0f32, 128.0, 80.0, 142.0, 108.0, 118.0, 88.0];
        for (i, w) in widths.into_iter().enumerate() {
            let row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .px(px(6.0))
                .h(px(28.0))
                .flex_none()
                .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(p.soft))
                .child(div().w(px(w)).h(px(9.0)).rounded_md().bg(p.soft))
                .child(div().flex_1().h(px(9.0)).rounded_md().bg(p.soft))
                .child(div().w(px(54.0)).h(px(9.0)).rounded_md().bg(p.soft))
                .with_animation(
                    SharedString::from(format!("search-placeholder-row-{}", i)),
                    Animation::new(Duration::from_millis(1100))
                        .repeat()
                        .with_easing(ease_in_out),
                    move |this, delta| {
                        let pulse = 0.38 + 0.45 * ((delta * std::f32::consts::PI).sin().abs());
                        this.opacity(pulse)
                    },
                );
            col = col.child(row);
        }
        col.into_any_element()
    }

    pub fn message_list(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let folder_info = self.folder_info_for(&self.selected_folder);
        let (total, unread) = folder_info
            .as_ref()
            .map(|f| (f.total, f.unread))
            .unwrap_or((0, 0));
        let active_search = self.active_saved_search();
        let title = active_search.map(|s| s.name.clone()).unwrap_or_else(|| {
            self.folder_display_path(
                folder_info
                    .as_ref()
                    .map(|f| f.name.as_str())
                    .unwrap_or(self.selected_folder.as_str()),
            )
        });
        let mut sub = match active_search {
            Some(s) => format!("{} matching “{}”", self.metas.len(), truncate(&s.query, 24)),
            None => {
                let mut sub = format!("{} messages", total);
                if unread > 0 {
                    sub = format!("{} · {} unread", sub, unread);
                }
                sub
            }
        };
        if !self.search.is_empty() {
            sub = if self.loading_list {
                "Searching all accounts...".to_string()
            } else {
                format!(
                    "{} matching “{}”",
                    self.metas.len(),
                    truncate(&self.search, 24)
                )
            };
        }
        let mut header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(8.0))
            .h(px(28.0))
            .flex_none()
            .border_b_1()
            .border_color(p.border)
            .child(
                selectable_meta_text(
                    format!("list-title-{}", self.selected_folder),
                    &title,
                    &p,
                    cx,
                )
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.fg)
                .line_height(px(18.0)),
            )
            .child(
                selectable_meta_text(format!("list-count-{}", self.selected_folder), &sub, &p, cx)
                    .text_xs()
                    .text_color(p.muted)
                    .line_height(px(16.0)),
            );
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
        let cols = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .px(px(6.0))
            .h(px(22.0))
            .flex_none()
            .bg(p.soft.opacity(0.6))
            .border_b_1()
            .border_color(p.border)
            .child(div().w(px(20.0)).flex_none())
            .child(div().w(px(16.0)).flex_none())
            .child(self.sort_header("From", SortKey::From, cx))
            .child(self.sort_header("Subject", SortKey::Subject, cx))
            .child(self.sort_header("Date", SortKey::Date, cx))
            .when(self.settings.show_size_column, |d| {
                d.child(self.sort_header("Size", SortKey::Size, cx))
            });
        let rows = self.visible_rows();
        let loading = self.loading_list || (self.startup_rx.is_some() && self.metas.is_empty());
        let searching = !self.search.trim().is_empty();
        let body: gpui::AnyElement = if loading {
            self.loading_placeholder(searching, cx)
        } else if rows.is_empty() {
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
                        .child(
                            if self.quick_filter.trim().is_empty()
                                && !self.filter_unread
                                && !self.filter_starred
                                && !self.filter_attachments
                                && self.search.trim().is_empty()
                            {
                                "All caught up"
                            } else {
                                "No matches"
                            },
                        ),
                )
                .child(
                    div()
                        .text_color(p.muted)
                        .text_xs()
                        .child("Get Messages to sync, or adjust the quick filter."),
                )
                .into_any_element()
        } else {
            let list = gpui::uniform_list(
                "msg-list",
                rows.len(),
                cx.processor(move |app, range: std::ops::Range<usize>, _window, cx| {
                    range
                        .map(|i| app.mail_row(&rows[i], cx))
                        .collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.list_scroll)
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
        let total_w = 68.0
            + self.col_from
            + self.col_width(SortKey::Subject)
            + self.col_date
            + if self.settings.show_size_column {
                self.col_size
            } else {
                0.0
            };
        let content_w = total_w.max(self.list_width);
        let mut list_col = div()
            .flex()
            .flex_col()
            .w(px(self.list_width))
            .flex_none()
            .h_full()
            .bg(p.surface)
            .child(header);
        if self.show_quick_filter {
            list_col = list_col.child(self.quick_filter_bar(cx));
        }
        list_col
            .child(
                div()
                    .id("msg-hscroll")
                    .overflow_x_scroll()
                    .restrict_scroll_to_axis()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .w(px(content_w))
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .child(cols)
                            .child(div().flex().flex_col().flex_1().min_h_0().child(body)),
                    ),
            )
            .into_any_element()
    }

    pub fn save_attachment(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(msg) = self.message.clone() else {
            return;
        };
        let Some(att) = msg.attachments.get(idx).cloned() else {
            return;
        };
        let data = if att.is_lazy() {
            match self.store.read_attachment(&msg.folder, &msg.id, idx) {
                Ok(a) => a.data,
                Err(e) => {
                    self.set_status(format!("Attachment read failed: {}", e));
                    return;
                }
            }
        } else {
            att.data.clone()
        };
        let default_name = att
            .filename
            .clone()
            .unwrap_or_else(|| "attachment.bin".into());
        run_async_dialog(
            cx,
            move || {
                rfd::FileDialog::new()
                    .set_file_name(&default_name)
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

    pub fn load_remote_images(&mut self, cx: &mut Context<Self>) {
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

    fn remote_images_button(
        &self,
        msg: &Message,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let cache = self.reading_cache.as_ref()?;
        if cache.remote_urls.is_empty() {
            return None;
        }
        let state = self
            .remote
            .as_ref()
            .filter(|r| r.folder == msg.folder && r.id == msg.id);
        if let Some(r) = state {
            if r.loading {
                return Some(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(px(10.5))
                        .text_color(p.muted)
                        .child("Loading images...")
                        .into_any_element(),
                );
            }
            if !r.images.is_empty() {
                return None;
            }
        }
        let n = cache.remote_urls.len();
        Some(
            div()
                .id("load-remote")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .h(px(22.0))
                .px(px(6.0))
                .flex_none()
                .rounded_md()
                .border_1()
                .border_color(p.border)
                .bg(p.soft.opacity(0.5))
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .on_click(cx.listener(|app, _ev, _w, cx| {
                    app.load_remote_images(cx);
                    cx.notify();
                }))
                .child(Icon::new(KitIcon::Image).size(px(11.0)).text_color(p.muted))
                .child(div().text_size(px(10.5)).text_color(p.muted).child(format!(
                    "Load {} image{}",
                    n,
                    if n == 1 { "" } else { "s" }
                )))
                .into_any_element(),
        )
    }

    pub fn reading_pane(&mut self, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let Some(msg) = self.message.clone() else {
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
                    |app, _cx| app.switch_view(AppView::Settings),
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
            ("Move back to Inbox", "notjunk")
        } else {
            ("Mark as Junk", "junk")
        };
        let actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .flex_none()
            .h(px(34.0))
            .overflow_hidden()
            .child(
                self.icon_button("rp-reply", KitIcon::Reply, "Reply", true, cx, |app, cx| {
                    app.compose_reply(false, cx)
                }),
            )
            .child(self.icon_button(
                "rp-reply-all",
                KitIcon::ReplyAll,
                "Reply All",
                true,
                cx,
                |app, cx| app.compose_reply(true, cx),
            ))
            .child(self.icon_button(
                "rp-forward",
                KitIcon::Forward,
                "Forward",
                true,
                cx,
                |app, cx| app.compose_forward(cx),
            ))
            .child(self.icon_button(
                "rp-flag",
                KitIcon::Star,
                if flagged { "Unflag" } else { "Flag" },
                true,
                cx,
                |app, cx| app.act_selected("flag", cx),
            ))
            .child(self.icon_button(
                "rp-archive",
                KitIcon::Archive,
                "Archive",
                true,
                cx,
                |app, cx| app.act_selected("archive", cx),
            ))
            .child(self.icon_button(
                "rp-junk",
                KitIcon::MailWarning,
                junk_label,
                true,
                cx,
                move |app, cx| {
                    if junk_op == "notjunk" {
                        app.move_back_to_inbox();
                    } else {
                        app.act_selected(junk_op, cx);
                    }
                },
            ))
            .child(self.icon_button(
                "rp-move",
                KitIcon::Folder,
                "Move To...",
                true,
                cx,
                |app, _cx| app.show_move_menu = true,
            ))
            .child(self.icon_button(
                "rp-save-eml",
                KitIcon::Download,
                "Save as .eml...",
                true,
                cx,
                |app, cx| app.save_message_eml(cx),
            ))
            .child(self.icon_button(
                "rp-delete",
                KitIcon::Trash,
                "Delete",
                true,
                cx,
                |app, cx| app.act_selected("delete", cx),
            ));

        let pane_inner_px =
            (window.viewport_size().width.as_f32() - self.folder_width - self.list_width - 56.0)
                .max(160.0);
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
                            &msg,
                            remote,
                            self.settings.body_as_plain_text,
                        )),
                        Arc::new(urls),
                    )
                }
            };
            self.reading_cache = Some(ReadingCache {
                folder: msg.folder.clone(),
                id: msg.id.clone(),
                width_bucket,
                body_html,
                remote_urls,
                subject: SharedString::from(subject_text),
                html,
                html_truncated,
            });
        }
        let subject_cached = self
            .reading_cache
            .as_ref()
            .map(|c| c.subject.clone())
            .unwrap_or_default();
        let floating_chips =
            !self.settings.comprehensive_attachments && !msg.attachments.is_empty();
        let mut body_col = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap(px(2.0))
            .px(px(20.0))
            .pt(px(12.0))
            .pb(px(if floating_chips { 62.0 } else { 12.0 }))
            .text_sm()
            .text_color(p.fg)
            .line_height(px(22.0));
        let body_html = self
            .reading_cache
            .as_ref()
            .map(|c| c.body_html.clone())
            .unwrap_or_default();
        let mailto = self.pending_mailto.clone();
        let weak = cx.weak_entity();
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
        .link_tooltip(move |url, _window, cx| {
            let url = url.to_string();
            let _ = weak.update(cx, |app, cx| {
                if app.hovered_link.as_deref() != Some(url.as_str()) {
                    app.hovered_link = Some(url);
                    cx.notify();
                }
            });
            cx.new(|_| LinkHoverTooltip).into()
        })
        .on_link_click(move |url, _ev, window, cx| {
            let url = url.trim();
            // `get` avoids slicing through a multi-byte UTF-8 character in a
            // hostile or unusual link; only an ASCII `mailto:` prefix matches.
            if url
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("mailto:"))
            {
                if let Ok(mut slot) = mailto.lock() {
                    *slot = Some(url.get(7..).unwrap_or("").to_string());
                }
                window.refresh();
            } else if is_openable_url(url) {
                cx.open_url(url);
            }
        });
        if let Some(btn) = self.remote_images_button(&msg, &p, cx) {
            body_col = body_col.child(div().flex().flex_row().justify_start().child(btn));
        }
        body_col = body_col.child(
            div()
                .id("body-hover")
                .w_full()
                .min_w_0()
                .on_hover(cx.listener(|app, hovered: &bool, _w, cx| {
                    if !*hovered && app.hovered_link.is_some() {
                        app.hovered_link = None;
                        cx.notify();
                    }
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|app, ev: &MouseDownEvent, _w, cx| {
                        app.open_reading_menu_at(
                            ev.position.x.as_f32(),
                            ev.position.y.as_f32(),
                            ReadingMenuTarget::Body,
                        );
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .child(body_view),
        );
        let comprehensive = self.settings.comprehensive_attachments;
        let mut attachments_footer: Option<gpui::AnyElement> = None;
        let mut floating_attachments: Option<gpui::AnyElement> = None;
        if !msg.attachments.is_empty() && comprehensive {
            let mut rows = div().flex().flex_col().gap(px(1.0)).w_full();
            for (att_idx, att) in msg.attachments.iter().enumerate() {
                let is_pdf = att.content_type.eq_ignore_ascii_case("application/pdf")
                    || att
                        .filename
                        .as_deref()
                        .map(|f| f.to_ascii_lowercase().ends_with(".pdf"))
                        .unwrap_or(false);
                let filename = att.filename.clone().unwrap_or_else(|| "(unnamed)".into());
                let mut row = div()
                    .id(SharedString::from(format!(
                        "att-row-{}-{}",
                        att.filename.as_deref().unwrap_or("x"),
                        att_idx
                    )))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .min_w_0()
                    .h(px(24.0))
                    .px(px(4.0))
                    .rounded_md()
                    .hover(|s| s.bg(p.hover));
                if is_pdf {
                    row = row
                        .cursor_pointer()
                        .tooltip(|window, cx| Tooltip::new("Open PDF").build(window, cx))
                        .on_click(cx.listener(move |app, _ev, window, cx| {
                            app.open_pdf_editor(att_idx, window, cx);
                            cx.notify();
                        }));
                }
                row = row
                    .child(
                        Icon::new(if is_pdf {
                            KitIcon::FileText
                        } else {
                            KitIcon::Paperclip
                        })
                        .size(px(13.0))
                        .flex_none()
                        .text_color(if is_pdf {
                            p.accent
                        } else {
                            p.muted
                        }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.fg)
                            .child(filename),
                    )
                    .when(is_pdf, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .px(px(4.0))
                                .py(px(1.0))
                                .rounded_sm()
                                .bg(p.accent.opacity(0.12))
                                .text_size(px(9.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.accent)
                                .child("PDF"),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(p.muted)
                            .child(fmt_size(att.size())),
                    )
                    .child(self.icon_button_compact(
                        SharedString::from(format!("att-save-{att_idx}")),
                        KitIcon::Download,
                        "Save",
                        true,
                        cx,
                        move |app, cx| app.save_attachment(att_idx, cx),
                    ));
                rows = rows.child(row);
            }
            attachments_footer = Some(
                div()
                    .id("attachments-footer")
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .flex_none()
                    .w_full()
                    .max_h(px(132.0))
                    .overflow_y_scroll()
                    .border_t_1()
                    .border_color(p.border)
                    .bg(p.surface)
                    .px(px(16.0))
                    .py(px(5.0))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.muted)
                            .child(format!(
                                "{} ATTACHMENT{}",
                                msg.attachments.len(),
                                if msg.attachments.len() == 1 { "" } else { "S" }
                            )),
                    )
                    .child(rows)
                    .into_any_element(),
            );
        } else if !msg.attachments.is_empty() {
            let mut chips = div()
                .id("attachments-floating")
                .absolute()
                .right(px(16.0))
                .bottom(px(12.0))
                .max_w(px(560.0))
                .flex()
                .flex_row()
                .flex_wrap()
                .justify_end()
                .items_center()
                .gap_2()
                .occlude();
            for (att_idx, att) in msg.attachments.iter().enumerate() {
                let is_pdf = att.content_type.eq_ignore_ascii_case("application/pdf")
                    || att
                        .filename
                        .as_deref()
                        .map(|f| f.to_ascii_lowercase().ends_with(".pdf"))
                        .unwrap_or(false);
                let filename = att.filename.clone().unwrap_or_else(|| "(unnamed)".into());
                let type_label = if is_pdf {
                    "PDF".to_string()
                } else {
                    att.content_type
                        .split('/')
                        .next_back()
                        .unwrap_or("file")
                        .to_ascii_uppercase()
                };
                let mut chip = div()
                    .id(SharedString::from(format!(
                        "att-chip-{}-{}",
                        att.filename.as_deref().unwrap_or("x"),
                        att_idx
                    )))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .max_w(px(260.0))
                    .h(px(32.0))
                    .pl(px(5.0))
                    .pr(px(2.0))
                    .rounded_lg()
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface)
                    .shadow_lg();
                if is_pdf {
                    chip = chip
                        .cursor_pointer()
                        .hover(|s| s.border_color(p.accent.opacity(0.65)))
                        .tooltip(|window, cx| Tooltip::new("Open PDF").build(window, cx))
                        .on_click(cx.listener(move |app, _ev, window, cx| {
                            app.open_pdf_editor(att_idx, window, cx);
                            cx.notify();
                        }));
                }
                chip = chip
                    .child(
                        div()
                            .w(px(22.0))
                            .h(px(22.0))
                            .flex_none()
                            .rounded_md()
                            .bg(if is_pdf {
                                p.accent.opacity(0.14)
                            } else {
                                p.soft
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(if is_pdf {
                                    KitIcon::FileText
                                } else {
                                    KitIcon::Paperclip
                                })
                                .size(px(12.0))
                                .text_color(if is_pdf {
                                    p.accent
                                } else {
                                    p.muted
                                }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.fg)
                                    .line_height(px(14.0))
                                    .child(filename),
                            )
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .text_color(p.muted)
                                    .line_height(px(12.0))
                                    .child(format!("{} · {}", type_label, fmt_size(att.size()))),
                            ),
                    )
                    .child(self.icon_button_compact(
                        SharedString::from(format!("att-save-{att_idx}")),
                        KitIcon::Download,
                        "Save",
                        true,
                        cx,
                        move |app, cx| app.save_attachment(att_idx, cx),
                    ));
                chips = chips.child(chip);
            }
            floating_attachments = Some(chips.into_any_element());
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

        let subject_id = SharedString::from(format!("subject-{}-{}", msg.folder, msg.id));
        let subject_view = gpui_base::TextView::html(
            gpui::ElementId::Name(subject_id),
            SharedString::from(format!("<div>{}</div>", html_view::escape(&subject_cached))),
        )
        .selectable(true)
        .style(
            gpui_base::TextViewStyle::from_theme(&gpui_base::Theme::global(cx))
                .with_foreground(p.fg)
                .with_muted_foreground(p.muted)
                .with_border(p.border)
                .with_link(p.accent),
        )
        .text_lg()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.fg)
        .line_height(px(24.0))
        .w_full()
        .min_w_0();
        div()
            .id("reading-pane")
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(p.surface)
            .relative()
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|app, ev: &MouseDownEvent, _w, cx| {
                    app.open_reading_menu_at(
                        ev.position.x.as_f32(),
                        ev.position.y.as_f32(),
                        ReadingMenuTarget::Body,
                    );
                    cx.notify();
                }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .px(px(20.0))
                    .pt(px(18.0))
                    .pb(px(12.0))
                    .h(px(176.0))
                    .flex_none()
                    .overflow_hidden()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .id("reading-subject")
                            .w_full()
                            .min_w_0()
                            .h(px(48.0))
                            .flex_none()
                            .overflow_hidden()
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|app, ev: &MouseDownEvent, _w, cx| {
                                    app.open_reading_menu_at(
                                        ev.position.x.as_f32(),
                                        ev.position.y.as_f32(),
                                        ReadingMenuTarget::Subject,
                                    );
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .child(subject_view),
                    )
                    .child(
                        div()
                            .id("reading-sender")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .h(px(40.0))
                            .flex_none()
                            .overflow_hidden()
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|app, ev: &MouseDownEvent, _w, cx| {
                                    app.open_reading_menu_at(
                                        ev.position.x.as_f32(),
                                        ev.position.y.as_f32(),
                                        ReadingMenuTarget::Sender,
                                    );
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .child(self.avatar(&from_label, 40.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        selectable_meta_text(
                                            format!("from-{}-{}", msg.folder, msg.id),
                                            &from_label,
                                            &p,
                                            cx,
                                        )
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.fg)
                                        .line_height(px(18.0)),
                                    )
                                    .child(
                                        selectable_meta_text(
                                            format!("to-{}-{}", msg.folder, msg.id),
                                            &recipients,
                                            &p,
                                            cx,
                                        )
                                        .text_xs()
                                        .text_color(p.muted)
                                        .line_height(px(16.0)),
                                    ),
                            )
                            .child(
                                selectable_meta_text(
                                    format!("date-{}-{}", msg.folder, msg.id),
                                    &match self.settings.date_format {
                                        DateFormat::Dmy => date_dmy(msg.date.or(msg.internal_date)),
                                        DateFormat::Friendly => msg
                                            .date
                                            .map(rustbird_mime::format_date)
                                            .unwrap_or_default(),
                                    },
                                    &p,
                                    cx,
                                )
                                .text_xs()
                                .text_color(p.muted)
                                .line_height(px(16.0)),
                            ),
                    )
                    .child(actions),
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
            .when_some(floating_attachments, |d, floating| d.child(floating))
            .when_some(attachments_footer, |d, footer| d.child(footer))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(id: &str, from: &str, subject: &str) -> MessageMeta {
        MessageMeta {
            id: id.to_string(),
            from: from.to_string(),
            subject: subject.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn quick_filter_ranks_subject_then_headers_then_content() {
        let subject = meta("s", "bob@example.com", "Quarterly invoice");
        let header = meta("h", "invoice@example.com", "Hello");
        let content = meta("c", "carol@example.com", "Greetings");
        let none = meta("n", "dave@example.com", "Other");
        let ids: HashSet<String> = ["c".to_string()].into_iter().collect();
        assert_eq!(quick_filter_rank(&subject, "invoice", Some(&ids)), Some(0));
        assert_eq!(quick_filter_rank(&header, "invoice", Some(&ids)), Some(1));
        assert_eq!(quick_filter_rank(&content, "invoice", Some(&ids)), Some(2));
        assert_eq!(quick_filter_rank(&none, "invoice", Some(&ids)), None);
    }
}
