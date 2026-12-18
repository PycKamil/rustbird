// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Address Book tab: search, vCard import/export, contact list and add form.

use super::*;

impl DesignApp {
    pub fn addressbook_tab(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let contacts: Vec<Contact> = if self.addr_search.trim().is_empty() {
            self.address_book.contacts.clone()
        } else {
            self.address_book
                .search(&self.addr_search)
                .into_iter()
                .cloned()
                .collect()
        };
        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        for c in &contacts {
            let mut row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .rounded_lg()
                .border_1()
                .border_color(p.border)
                .bg(p.surface)
                .px(px(12.0))
                .py(px(9.0))
                .child(self.avatar(&c.name, 32.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .truncate()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.fg)
                                .child(c.name.clone()),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_sm()
                                .text_color(p.muted)
                                .child(c.emails.join(", ")),
                        ),
                );
            if !c.phones.is_empty() {
                row = row.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(p.muted)
                        .child(format!("tel {}", c.phones.join(", "))),
                );
            }
            if let Some(org) = &c.org {
                row = row.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(p.muted)
                        .child(org.clone()),
                );
            }
            let edit_contact = c.clone();
            let delete_id = c.id.clone();
            row = row
                .child(self.icon_button(
                    SharedString::from(format!("contact-edit-{}", c.id)),
                    KitIcon::PenLine,
                    "Edit contact",
                    true,
                    cx,
                    move |app, _cx| {
                        app.contact_edit_id = Some(edit_contact.id.clone());
                        app.contact_name = edit_contact.name.clone();
                        app.contact_email = edit_contact.emails.first().cloned().unwrap_or_default();
                        app.contact_phone = edit_contact.phones.first().cloned().unwrap_or_default();
                        app.set_status("Editing contact");
                    },
                ))
                .child(self.icon_button(
                    SharedString::from(format!("contact-delete-{}", c.id)),
                    KitIcon::Trash,
                    "Delete contact",
                    true,
                    cx,
                    move |app, _cx| {
                        let id = delete_id.clone();
                        app.address_book.contacts.retain(|x| x.id != id);
                        if app.contact_edit_id.as_deref() == Some(id.as_str()) {
                            app.contact_edit_id = None;
                            app.contact_name.clear();
                            app.contact_email.clear();
                            app.contact_phone.clear();
                        }
                        let _ = app.address_book.save(&app.profile_dir.clone());
                        app.set_status("Contact deleted");
                    },
                ));
            rows.push(row.into_any_element());
        }
        let mut list = div()
            .id("addr-scroll")
            .track_scroll(&self.overlay_scroll)
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .flex_1()
            .min_h_0()
            .px(px(24.0))
            .py(px(16.0));
        if rows.is_empty() {
            list = list.child(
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
                            .child(Icon::new(KitIcon::BookUser).text_color(p.muted)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.fg)
                            .child(if self.addr_search.trim().is_empty() {
                                "No contacts yet"
                            } else {
                                "No matching contacts"
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Add a contact below or import a vCard file."),
                    ),
            );
        } else {
            list = list.children(rows);
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .bg(p.surface)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(24.0))
                    .h(px(54.0))
                    .flex_none()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.fg)
                            .child("Address Book"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!("{} contact(s)", self.address_book.contacts.len())),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .w(px(240.0))
                            .flex_none()
                            .child(self.text_input(FieldId::AddrSearch, "addr-search", false, cx)),
                    )
                    .child(self.small_button(
                        "addr-import",
                        "Import vCard",
                        BtnStyle::Normal,
                        true,
                        cx,
                        |_app, cx| {
                            run_async_dialog(
                                cx,
                                || {
                                    let path = rfd::FileDialog::new()
                                        .add_filter("vCard", &["vcf"])
                                        .pick_file()?;
                                    let text = std::fs::read_to_string(&path).ok()?;
                                    Some(AddressBook::from_vcard(&text))
                                },
                                |app, contacts, _cx| {
                                    if let Some(contacts) = contacts {
                                        let n = contacts.len();
                                        for c in contacts {
                                            app.address_book.upsert(c);
                                        }
                                        let _ = app.address_book.save(&app.profile_dir.clone());
                                        app.set_status(format!("Imported {} contacts", n));
                                    }
                                },
                            );
                        },
                    ))
                    .child(self.small_button(
                        "addr-export",
                        "Export vCard",
                        BtnStyle::Normal,
                        true,
                        cx,
                        |_app, cx| {
                            run_async_dialog(
                                cx,
                                || {
                                    rfd::FileDialog::new()
                                        .set_file_name("addressbook.vcf")
                                        .save_file()
                                },
                                |app, path, _cx| {
                                    if let Some(path) = path {
                                        let _ = std::fs::write(&path, app.address_book.to_vcard());
                                        app.set_status("Address book exported");
                                    }
                                },
                            );
                        },
                    )),
            )
            .child(list)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px(px(24.0))
                    .py(px(12.0))
                    .flex_none()
                    .border_t_1()
                    .border_color(p.border)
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
                                    .child(if self.contact_edit_id.is_some() {
                                        "EDIT CONTACT"
                                    } else {
                                        "ADD CONTACT"
                                    }),
                            )
                            .when(self.contact_edit_id.is_some(), |d| {
                                d.child(self.button(
                                    "contact-cancel-edit",
                                    "Cancel",
                                    BtnStyle::Quiet,
                                    true,
                                    cx,
                                    |app, _cx| {
                                        app.contact_edit_id = None;
                                        app.contact_name.clear();
                                        app.contact_email.clear();
                                        app.contact_phone.clear();
                                    },
                                ))
                            }),
                    )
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
                                    .child(self.text_input(
                                        FieldId::ContactName,
                                        "contact-name",
                                        false,
                                        cx,
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(self.text_input(
                                        FieldId::ContactEmail,
                                        "contact-email",
                                        false,
                                        cx,
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(self.text_input(
                                        FieldId::ContactPhone,
                                        "contact-phone",
                                        false,
                                        cx,
                                    )),
                            )
                            .child(self.button(
                                "contact-add",
                                if self.contact_edit_id.is_some() { "Save" } else { "Add" },
                                BtnStyle::Primary,
                                true,
                                cx,
                                |app, _cx| {
                                    if !app.contact_email.trim().is_empty() {
                                        let name = if app.contact_name.trim().is_empty() {
                                            app.contact_email.trim().to_string()
                                        } else {
                                            app.contact_name.trim().to_string()
                                        };
                                        let emails = vec![app.contact_email.trim().to_string()];
                                        let phones = if app.contact_phone.trim().is_empty() {
                                            vec![]
                                        } else {
                                            vec![app.contact_phone.trim().to_string()]
                                        };
                                        if let Some(id) = app.contact_edit_id.take() {
                                            if let Some(c) = app
                                                .address_book
                                                .contacts
                                                .iter_mut()
                                                .find(|c| c.id == id)
                                            {
                                                c.name = name;
                                                c.emails = emails;
                                                c.phones = phones;
                                            }
                                            app.set_status("Contact updated");
                                        } else {
                                            app.address_book.upsert(Contact {
                                                id: String::new(),
                                                name,
                                                emails,
                                                phones,
                                                org: None,
                                                notes: None,
                                            });
                                            app.set_status("Contact saved");
                                        }
                                        let _ = app.address_book.save(&app.profile_dir.clone());
                                        app.contact_name.clear();
                                        app.contact_email.clear();
                                        app.contact_phone.clear();
                                    }
                                },
                            )),
                    ),
            )
            .into_any_element()
    }
}
