// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's message tags (Message ›
// Tag menu, number-key shortcuts, Settings › Tags) (MPL-2.0); see NOTICE.

//! Message tags in the GUI: the Tag menu (toolbar and row context
//! menu), the 1–9 / 0 shortcuts, tag markers in the message list and
//! reading pane, and the Tags section of Settings. Definitions are
//! `rustbird_core::TagSet` (`<profile>/tags.json`, shared with the
//! CLI); per-message tags live in the store and sync as IMAP keywords.
//!
//! Tag colors are user data (the color *is* the tag), so they are the
//! one place this UI draws non-theme colors; every marker also carries
//! the tag name (text or tooltip) so meaning never rests on color alone.

use super::*;
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use rustbird_core::tags::{self as tagmod, TagSet};

/// Colors offered when creating or recoloring a tag (Thunderbird's
/// default tag colors first). Names keep the picker readable without
/// relying on color.
pub(crate) const TAG_COLORS: [(&str, &str); 10] = [
    ("Red", "#ff0000"),
    ("Orange", "#ff9900"),
    ("Green", "#009900"),
    ("Blue", "#3333ff"),
    ("Purple", "#993399"),
    ("Teal", "#008b8b"),
    ("Pink", "#d6336c"),
    ("Brown", "#8b5a2b"),
    ("Gold", "#c99a06"),
    ("Gray", "#8c959f"),
];

/// Text inputs this module owns (created with the others).
pub(crate) const TAG_INPUTS: [FieldId; 1] = [FieldId::TagName];

/// One entry of a Tag menu, captured at render.
#[derive(Clone, Debug)]
pub(crate) struct TagMenuItem {
    key: String,
    name: String,
    color: Hsla,
    checked: bool,
}

pub(crate) fn tag_hsla(hex: &str) -> Hsla {
    rgb(tagmod::color_rgb(hex).unwrap_or(0x8c959f)).into()
}

/// First palette color no tag uses yet (the default for a new tag).
pub(crate) fn unused_color(defs: &TagSet) -> &'static str {
    TAG_COLORS
        .iter()
        .map(|(_, c)| *c)
        .find(|c| !defs.tags.iter().any(|t| t.color.eq_ignore_ascii_case(c)))
        .unwrap_or(TAG_COLORS[0].1)
}

fn color_name(hex: &str) -> String {
    TAG_COLORS
        .iter()
        .find(|(_, c)| c.eq_ignore_ascii_case(hex))
        .map(|(n, _)| n.to_string())
        .unwrap_or_else(|| hex.to_string())
}

fn swatch(color: Hsla, size_px: f32) -> gpui::Div {
    div()
        .w(px(size_px))
        .h(px(size_px))
        .flex_none()
        .rounded_full()
        .bg(color)
}

/// Width the list-row tag marker takes (for the subject ellipsis budget).
pub(crate) fn tag_dots_px(tags: &[String]) -> f32 {
    match tags.len() {
        0 => 0.0,
        n => 8.0 + n.min(3) as f32 * 11.0 + if n > 3 { 18.0 } else { 0.0 },
    }
}

impl RustbirdApp {
    fn tag_color(&self, key: &str) -> Hsla {
        tag_hsla(self.tag_defs.color(key))
    }

    fn tag_label(&self, key: &str) -> String {
        self.tag_defs.display_name(key).to_string()
    }

    /// Menu entries for a message carrying `tags`: every defined tag
    /// (checked when set), then any undefined keywords it carries.
    pub(crate) fn tag_menu_items(&self, tags: &[String]) -> Vec<TagMenuItem> {
        let has = |k: &str| tags.iter().any(|t| t.eq_ignore_ascii_case(k));
        let mut items: Vec<TagMenuItem> = self
            .tag_defs
            .tags
            .iter()
            .map(|t| TagMenuItem {
                key: t.key.clone(),
                name: t.name.clone(),
                color: tag_hsla(&t.color),
                checked: has(&t.key),
            })
            .collect();
        for t in tags {
            if self.tag_defs.get(t).is_none() {
                items.push(TagMenuItem {
                    key: t.clone(),
                    name: t.clone(),
                    color: self.tag_color(t),
                    checked: true,
                });
            }
        }
        items
    }

    /// Fill a Tag menu: one checkable row per tag (swatch, name, number
    /// shortcut), then Remove All Tags and Manage Tags…. `id` selects
    /// that message first (row context menu); `None` acts on the
    /// current selection (toolbar).
    pub(crate) fn fill_tag_menu(
        mut menu: PopupMenu,
        app: gpui::WeakEntity<RustbirdApp>,
        items: Vec<TagMenuItem>,
        id: Option<String>,
    ) -> PopupMenu {
        let run = move |app: &gpui::WeakEntity<RustbirdApp>,
                        id: &Option<String>,
                        op: String,
                        cx: &mut App| {
            let id = id.clone();
            let _ = app.update(cx, move |app, cx| {
                app.blur_fields();
                if let Some(id) = &id {
                    app.select_for_action(id);
                }
                app.act_selected(&op);
                cx.notify();
            });
        };
        let any_checked = items.iter().any(|i| i.checked);
        for (i, item) in items.into_iter().enumerate() {
            let shortcut = if i < 9 {
                (i + 1).to_string()
            } else {
                String::new()
            };
            let (name, color) = (item.name.clone(), item.color);
            let app = app.clone();
            let id = id.clone();
            let op = format!("tag:{}", item.key);
            menu = menu.item(
                PopupMenuItem::element(move |_w, cx| {
                    let muted = cx.theme().muted_foreground;
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .min_w(px(160.0))
                        .child(swatch(color, 10.0))
                        .child(div().flex_1().child(name.clone()))
                        .child(div().text_xs().text_color(muted).child(shortcut.clone()))
                })
                .checked(item.checked)
                .on_click(move |_ev, _w, cx| run(&app, &id, op.clone(), cx)),
            );
        }
        let clear_app = app.clone();
        let clear_id = id.clone();
        menu = menu.separator().item(
            PopupMenuItem::new("Remove All Tags")
                .disabled(!any_checked)
                .on_click(move |_ev, _w, cx| run(&clear_app, &clear_id, "untag-all".into(), cx)),
        );
        menu.item(
            PopupMenuItem::new("Manage Tags…").on_click(move |_ev, _w, cx| {
                let _ = app.update(cx, |app, cx| {
                    app.open_tag_settings();
                    cx.notify();
                });
            }),
        )
    }

    /// Toolbar Tag button (dropdown) for the selected message.
    pub(crate) fn tag_menu_button(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let msg = self.message.as_ref();
        let items = self.tag_menu_items(msg.map(|m| m.tags.as_slice()).unwrap_or(&[]));
        let app = cx.weak_entity();
        Button::new("rp-tag")
            .ghost()
            .icon(Icon::new(KitIcon::Tag))
            .tooltip("Tag (1–9, 0 removes all)")
            .disabled(msg.is_none())
            .dropdown_menu(move |menu, _w, _cx| {
                Self::fill_tag_menu(menu, app.clone(), items.clone(), None)
            })
            .into_any_element()
    }

    /// List-row marker: up to three tag dots (+N), names in a tooltip.
    pub(crate) fn tag_dots(
        &self,
        id: &str,
        tags: &[String],
        muted: Hsla,
    ) -> Option<gpui::AnyElement> {
        if tags.is_empty() {
            return None;
        }
        let names: SharedString = tags
            .iter()
            .map(|t| self.tag_label(t))
            .collect::<Vec<_>>()
            .join(", ")
            .into();
        let mut d = div()
            .id(SharedString::from(format!("tags-{}", id)))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.0))
            .flex_none();
        for t in tags.iter().take(3) {
            d = d.child(swatch(self.tag_color(t), 8.0));
        }
        if tags.len() > 3 {
            d = d.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(format!("+{}", tags.len() - 3)),
            );
        }
        Some(
            d.tooltip(move |w, cx| Tooltip::new(names.clone()).build(w, cx))
                .into_any_element(),
        )
    }

    /// Reading-pane tag line: a dot and the name for each tag.
    pub(crate) fn tag_line(&self, tags: &[String], fg: Hsla) -> Option<gpui::AnyElement> {
        if tags.is_empty() {
            return None;
        }
        let mut row = div().flex().flex_row().flex_wrap().items_center().gap_3();
        for t in tags {
            row = row.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .text_xs()
                    .text_color(fg)
                    .child(swatch(self.tag_color(t), 8.0))
                    .child(self.tag_label(t)),
            );
        }
        Some(row.into_any_element())
    }

    /// `tag:<keyword>` toggles one tag, `untag-all` clears them, on
    /// message `id` in the current folder.
    pub(crate) fn apply_tag_op(&mut self, id: &str, op: &str) {
        let (result, what) = if op == "untag-all" {
            (
                self.store.set_tags::<&str>(id, &[]),
                "Removed all tags".to_string(),
            )
        } else {
            let key = &op["tag:".len()..];
            let name = self.tag_label(key);
            match self.store.toggle_tag(id, key) {
                Ok(true) => (Ok(self.store.tags_of(id)), format!("Tagged “{}”", name)),
                Ok(false) => (
                    Ok(self.store.tags_of(id)),
                    format!("Removed tag “{}”", name),
                ),
                Err(e) => (Err(e), String::new()),
            }
        };
        match result {
            Ok(tags) => {
                if let Some(m) = self.message.as_mut().filter(|m| m.id == id) {
                    m.tags = tags.clone();
                }
                for meta in self.metas.iter_mut().filter(|m| m.id == id) {
                    meta.tags = tags.clone();
                }
                self.push_requested = true;
                self.set_status(what);
            }
            Err(e) => self.set_status(format!("Tagging failed: {}", e)),
        }
    }

    /// Thunderbird's number keys: 1–9 toggle the Nth tag, 0 removes all.
    pub(crate) fn tag_shortcut(&mut self, digit: u8) {
        if self.selected_id.is_none() {
            return;
        }
        if digit == 0 {
            self.act_selected("untag-all");
        } else if let Some(t) = self.tag_defs.tags.get(digit as usize - 1) {
            let op = format!("tag:{}", t.key);
            self.act_selected(&op);
        }
    }

    pub(crate) fn open_tag_settings(&mut self) {
        self.blur_fields();
        self.tag_defs = TagSet::load(&self.profile_dir);
        self.new_tag_color = unused_color(&self.tag_defs).to_string();
        self.show_settings = true;
    }

    fn save_tag_defs(&mut self) {
        if let Err(e) = self.tag_defs.save(&self.profile_dir) {
            self.set_status(format!("Could not save tags: {}", e));
        }
    }

    pub(crate) fn add_tag_from_settings(&mut self) {
        let name = self.new_tag_name.trim().to_string();
        if name.is_empty() {
            self.set_status("Type a name for the new tag");
            return;
        }
        if self
            .tag_defs
            .tags
            .iter()
            .any(|t| t.name.eq_ignore_ascii_case(&name))
        {
            self.set_status(format!("A tag named “{}” already exists", name));
            return;
        }
        let color = self.new_tag_color.clone();
        match self.tag_defs.add(&name, &color) {
            Ok(_) => {
                self.save_tag_defs();
                self.new_tag_name.clear();
                self.new_tag_color = unused_color(&self.tag_defs).to_string();
                self.set_status(format!("Added tag “{}”", name));
            }
            Err(e) => self.set_status(e),
        }
    }

    /// Color dropdown: swatch + color name per entry.
    fn color_picker(
        &self,
        id: SharedString,
        current: &str,
        cx: &mut Context<Self>,
        set: impl Fn(&mut RustbirdApp, &str) + 'static,
    ) -> gpui::AnyElement {
        let entity = cx.weak_entity();
        let set = std::rc::Rc::new(set);
        let current = current.to_string();
        Button::new(id)
            .small()
            .outline()
            .label(color_name(&current))
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _w, _cx| {
                for (name, hex) in TAG_COLORS {
                    let entity = entity.clone();
                    let set = set.clone();
                    let color = tag_hsla(hex);
                    menu = menu.item(
                        PopupMenuItem::element(move |_w, _cx| {
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(swatch(color, 10.0))
                                .child(name)
                        })
                        .checked(hex.eq_ignore_ascii_case(&current))
                        .on_click(move |_ev, _w, cx| {
                            let _ = entity.update(cx, |app, cx| {
                                set(app, hex);
                                cx.notify();
                            });
                        }),
                    );
                }
                menu
            })
            .into_any_element()
    }

    /// Settings › Tags: the tag list (color, delete) and an add row.
    pub(crate) fn tag_settings(&self, p: &Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut col = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(Self::settings_section(p, "Tags"));
        col = col.child(
            div()
                .px(px(12.0))
                .pb_1()
                .text_xs()
                .text_color(p.muted)
                .child(
                    "Label messages across folders. With a message selected, press 1–9 to \
                     toggle a tag and 0 to remove all. Tags sync to IMAP servers as keywords, \
                     so Thunderbird shows the same tags.",
                ),
        );
        for (i, t) in self.tag_defs.tags.iter().enumerate() {
            let key = t.key.clone();
            let key_del = t.key.clone();
            let name = t.name.clone();
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .px(px(12.0))
                    .py(px(5.0))
                    .child(swatch(tag_hsla(&t.color), 10.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_baseline()
                            .gap_2()
                            .child(div().text_sm().text_color(p.fg).child(t.name.clone()))
                            .child(div().truncate().text_xs().text_color(p.muted).child(
                                if i < 9 {
                                    format!("{} · key {}", t.key, i + 1)
                                } else {
                                    t.key.clone()
                                },
                            )),
                    )
                    .child(self.color_picker(
                        SharedString::from(format!("tag-color-{}", t.key)),
                        &t.color,
                        cx,
                        move |app, hex| {
                            if let Some(t) = app.tag_defs.tags.iter_mut().find(|t| t.key == key) {
                                t.color = hex.to_string();
                            }
                            app.save_tag_defs();
                        },
                    ))
                    .child(self.icon_button(
                        SharedString::from(format!("tag-del-{}", t.key)),
                        KitIcon::Trash,
                        &format!("Delete tag “{}” (messages keep it as a keyword)", name),
                        true,
                        cx,
                        move |app, _cx| {
                            app.tag_defs.remove(&key_del);
                            app.save_tag_defs();
                            app.set_status(format!("Deleted tag “{}”", name));
                        },
                    )),
            );
        }
        if self.tag_defs.tags.is_empty() {
            col = col.child(
                div()
                    .px(px(12.0))
                    .py(px(5.0))
                    .text_sm()
                    .text_color(p.muted)
                    .child("No tags. Add one below."),
            );
        }
        let can_add = !self.new_tag_name.trim().is_empty();
        col.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px(px(12.0))
                .pt_1()
                .child(self.text_input(FieldId::TagName, "tag-new-name", false, cx))
                .child(self.color_picker(
                    "tag-new-color".into(),
                    &self.new_tag_color,
                    cx,
                    |app, hex| app.new_tag_color = hex.to_string(),
                ))
                .child(self.button(
                    "tag-add",
                    "Add Tag",
                    BtnStyle::Normal,
                    can_add,
                    cx,
                    |app, _cx| app.add_tag_from_settings(),
                )),
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dots_budget() {
        assert_eq!(tag_dots_px(&[]), 0.0);
        let three: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        assert_eq!(tag_dots_px(&three), 8.0 + 33.0);
        let mut five = three.clone();
        five.extend(["d".to_string(), "e".to_string()]);
        assert_eq!(tag_dots_px(&five), 8.0 + 33.0 + 18.0);
    }

    #[test]
    fn new_tag_color_avoids_used_ones() {
        let mut defs = TagSet::default();
        assert_eq!(unused_color(&defs), "#008b8b");
        defs.add("Receipts", "#008b8b").unwrap();
        assert_eq!(unused_color(&defs), "#d6336c");
    }

    #[test]
    fn palette_names_and_colors() {
        assert_eq!(color_name("#FF9900"), "Orange");
        assert_eq!(color_name("#123456"), "#123456");
        // The defaults' colors are all in the picker.
        for t in TagSet::default().tags {
            assert_ne!(color_name(&t.color), t.color, "{}", t.color);
        }
    }
}
