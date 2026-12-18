// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tasks tab: all VTODO tasks across calendars with add / complete / delete.

use super::*;

impl DesignApp {
    pub fn tasks_tab(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        let mut total = 0usize;
        let mut done = 0usize;
        for cal in &self.calendars {
            let cal_id = cal.id.clone();
            let cal_name = cal.name.clone();
            let tasks: Vec<_> = cal.tasks.clone();
            if tasks.is_empty() {
                continue;
            }
            rows.push(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(4.0))
                    .pt(px(10.0))
                    .pb(px(4.0))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.muted)
                            .child(cal_name.to_uppercase()),
                    )
                    .into_any_element(),
            );
            for t in tasks {
                total += 1;
                if t.completed {
                    done += 1;
                }
                let uid_toggle = t.uid.clone();
                let cal_toggle = cal_id.clone();
                let uid_del = t.uid.clone();
                let cal_del = cal_id.clone();
                let due_label = t
                    .due
                    .map(|d| format_ymd(d.div_euclid(86400)))
                    .unwrap_or_else(|| "No due date".to_string());
                rows.push(
                    div()
                        .id(SharedString::from(format!("task-{}-{}", cal_id, t.uid)))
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
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "task-check-{}-{}",
                                    cal_id, t.uid
                                )))
                                .flex()
                                .items_center()
                                .justify_center()
                                .w(px(22.0))
                                .h(px(22.0))
                                .flex_none()
                                .rounded_md()
                                .border_1()
                                .border_color(if t.completed { p.accent } else { p.border })
                                .when(t.completed, |d| d.bg(p.accent))
                                .cursor_pointer()
                                .on_click(cx.listener(move |app, _ev, _w, cx| {
                                    app.cal_toggle_task(&cal_toggle, &uid_toggle);
                                    cx.notify();
                                }))
                                .when(t.completed, |d| {
                                    d.child(
                                        Icon::new(KitIcon::Check)
                                            .size(px(14.0))
                                            .text_color(p.accent_fg),
                                    )
                                }),
                        )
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
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if t.completed { p.muted } else { p.fg })
                                        .child(t.summary.clone()),
                                )
                                .child(div().text_xs().text_color(p.muted).child(format!(
                                    "{} · {}",
                                    due_label,
                                    if t.completed { "Completed" } else { "Open" }
                                ))),
                        )
                        .child(self.icon_button(
                            SharedString::from(format!("task-del-{}-{}", cal_id, t.uid)),
                            KitIcon::Trash,
                            "Delete task",
                            true,
                            cx,
                            move |app, _cx| app.cal_delete_task(&cal_del, &uid_del),
                        ))
                        .into_any_element(),
                );
            }
        }
        let mut list = div()
            .id("tasks-scroll")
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
                            .child(Icon::new(KitIcon::Check).text_color(p.muted)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.fg)
                            .child("No tasks yet"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Add a task below to keep track of things to do."),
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
                    .gap_3()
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
                            .child("Tasks"),
                    )
                    .child(div().text_xs().text_color(p.muted).child(format!(
                        "{} open · {} completed",
                        total - done,
                        done
                    ))),
            )
            .child(list)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(24.0))
                    .py(px(12.0))
                    .flex_none()
                    .border_t_1()
                    .border_color(p.border)
                    .child(div().flex_1().min_w_0().child(self.text_input(
                        FieldId::TaskTitle,
                        "task-title",
                        false,
                        cx,
                    )))
                    .child(div().w(px(150.0)).flex_none().child(self.text_input(
                        FieldId::TaskDue,
                        "task-due",
                        false,
                        cx,
                    )))
                    .child(self.button(
                        "task-add",
                        "Add task",
                        BtnStyle::Primary,
                        true,
                        cx,
                        |app, _cx| app.cal_add_task(),
                    )),
            )
            .into_any_element()
    }
}
