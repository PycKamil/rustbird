// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Separate compose window (Thunderbird opens a new message in its own
//! window rather than an overlay).

use super::*;

pub fn open_compose_window(
    profile_dir: PathBuf,
    store: Store,
    profile: Profile,
    state: ComposeState,
    dirty: Arc<AtomicBool>,
    status: Arc<Mutex<Option<String>>>,
    cx: &mut Context<DesignApp>,
) {
    let bounds = Bounds::centered(None, size(px(780.0), px(700.0)), cx);
    let profile_dir2 = profile_dir.clone();
    gpui_kit::open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(gpui::TitlebarOptions {
                title: Some(SharedString::from("Write: (no subject)")),
                ..TitleBar::title_bar_options()
            }),
            ..TitleBar::window_options()
        },
        cx,
        move |window, cx| {
            cx.new(|cx| {
                ComposeWindow::new(
                    window,
                    cx,
                    profile_dir2,
                    store,
                    profile,
                    state,
                    dirty,
                    status,
                )
            })
        },
    )
    .detach_and_log_err(cx);
}

pub struct ComposeWindow {
    profile_dir: PathBuf,
    store: Store,
    profile: Profile,
    state: ComposeState,
    dirty: Arc<AtomicBool>,
    status: Arc<Mutex<Option<String>>>,
    focus_handle: FocusHandle,
    inputs: HashMap<FieldId, Entity<InputState>>,
    body_input: Entity<TextareaState>,
    _subs: Vec<Subscription>,
    pending: Option<Receiver<PendingResult>>,
    busy: bool,
    close_requested: bool,
    error: String,
    from_menu_open: bool,
}

impl Focusable for ComposeWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ComposeWindow {
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        profile_dir: PathBuf,
        store: Store,
        profile: Profile,
        state: ComposeState,
        dirty: Arc<AtomicBool>,
        status: Arc<Mutex<Option<String>>>,
    ) -> Self {
        let mut inputs = HashMap::new();
        let mut subs = Vec::new();
        for field in [
            FieldId::ComposeFrom,
            FieldId::ComposeTo,
            FieldId::ComposeCc,
            FieldId::ComposeBcc,
            FieldId::ComposeSubject,
        ] {
            let value = match field {
                FieldId::ComposeFrom => state.custom_from.clone(),
                FieldId::ComposeTo => state.to.clone(),
                FieldId::ComposeCc => state.cc.clone(),
                FieldId::ComposeBcc => state.bcc.clone(),
                _ => state.subject.clone(),
            };
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(field.placeholder())
                    .default_value(value)
            });
            let sub = cx.subscribe(&input, move |app, input, ev: &InputEvent, cx| {
                if let InputEvent::Change = ev {
                    let text = input.read(cx).value().to_string();
                    app.store_field(field, text);
                }
                cx.notify();
            });
            inputs.insert(field, input);
            subs.push(sub);
        }
        let body_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(FieldId::ComposeBody.placeholder())
                .soft_wrap(true)
        });
        body_input.update(cx, |s, cx| s.set_value(state.body.clone(), window, cx));
        let sub = cx.subscribe(&body_input, |app, input, ev: &InputEvent, cx| {
            if let InputEvent::Change = ev {
                let text = input.read(cx).value().to_string();
                app.store_field(FieldId::ComposeBody, text);
            }
            cx.notify();
        });
        subs.push(sub);
        ComposeWindow {
            profile_dir,
            store,
            profile,
            state,
            dirty,
            status,
            focus_handle: cx.focus_handle(),
            inputs,
            body_input,
            _subs: subs,
            pending: None,
            busy: false,
            close_requested: false,
            error: String::new(),
            from_menu_open: false,
        }
    }

    fn store_field(&mut self, field: FieldId, text: String) {
        match field {
            FieldId::ComposeFrom => self.state.custom_from = text,
            FieldId::ComposeTo => self.state.to = text,
            FieldId::ComposeCc => self.state.cc = text,
            FieldId::ComposeBcc => self.state.bcc = text,
            FieldId::ComposeSubject => self.state.subject = text,
            FieldId::ComposeBody => self.state.body = text,
            _ => {}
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
        let input = match self.inputs.get(&field) {
            Some(state) => div()
                .id(id)
                .flex_1()
                .min_w_0()
                .child(Input::new(state))
                .into_any_element(),
            None => div().id(id).into_any_element(),
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .w(px(60.0))
                    .flex_none()
                    .text_sm()
                    .text_color(p.muted)
                    .child(label.to_string()),
            )
            .child(input)
            .into_any_element()
    }

    fn action(&mut self, action: ComposeAction, _window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(account) = self
            .profile
            .accounts
            .iter()
            .find(|a| a.id == self.state.account_id)
            .cloned()
            .or_else(|| self.profile.accounts.first().cloned())
        else {
            self.error = "No account configured. Add one in Settings.".into();
            return;
        };
        if self.state.recipients().0.is_empty() {
            self.error = "Enter at least one recipient in To:".into();
            return;
        }
        let msg = match self.state.to_message(&account, &self.store) {
            Ok(m) => m,
            Err(e) => {
                self.error = e;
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
                    self.finish("Draft saved");
                }
                Err(e) => self.error = format!("Save draft failed: {}", e),
            },
            ComposeAction::Later => match rustbird_app::send::queue_outbox(&self.store, &account, &raw) {
                Ok(_) => {
                    self.finish("Queued in Outbox (Send Later)");
                }
                Err(e) => self.error = format!("Queue failed: {}", e),
            },
            ComposeAction::Send => {
                if account.smtp.is_none() {
                    self.error =
                        "Account has no SMTP server configured. Add one in Settings, or Save Draft."
                            .into();
                    return;
                }
                let store = self.store.clone();
                let profile_dir = self.profile_dir.clone();
                let reply_source = self.state.reply_source.clone();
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
                            format!("OK: Sent - {}", sent.server_reply)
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
                self.busy = true;
                self.error.clear();
                cx.spawn(async move |this, cx| loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(120))
                        .await;
                    let done = this
                        .update(cx, |app, cx| {
                            let Some(rx) = &app.pending else {
                                return true;
                            };
                            match rx.try_recv() {
                                Ok(res) => {
                                    app.pending = None;
                                    app.busy = false;
                                    if res.text.starts_with("OK:") {
                                        let msg = res.text.trim_start_matches("OK:").trim().to_string();
                                        app.finish(&msg);
                                    } else {
                                        app.error = res
                                            .text
                                            .trim_start_matches("ERR:")
                                            .trim()
                                            .to_string();
                                    }
                                    cx.notify();
                                    true
                                }
                                Err(std::sync::mpsc::TryRecvError::Empty) => false,
                                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                    app.pending = None;
                                    app.busy = false;
                                    true
                                }
                            }
                        })
                        .unwrap_or(true);
                    if done {
                        break;
                    }
                })
                .detach();
            }
        }
    }

    fn finish(&mut self, status: &str) {
        self.dirty.store(true, Ordering::SeqCst);
        if let Ok(mut slot) = self.status.lock() {
            *slot = Some(status.to_string());
        }
        self.close_requested = true;
    }

    fn render_inner(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let mut body = div()
            .id("compose-body-scroll")
            .flex()
            .flex_col()
            .gap_2()
            .px(px(12.0))
            .py(px(10.0))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();

        // From row: active identity plus a `+` button that opens the
        // in-place identity dropdown (other accounts + Custom).
        let active = self
            .profile
            .accounts
            .iter()
            .find(|a| a.id == self.state.account_id)
            .or_else(|| self.profile.accounts.first());
        let from_error = self.state.custom_from_error();
        let from_invalid = from_error.is_some();
        let mut from_line = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .flex_1();
        if self.state.from_custom {
            if let Some(state) = self.inputs.get(&FieldId::ComposeFrom) {
                from_line = from_line.child(
                    div()
                        .id("compose-from-custom")
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_1()
                        .min_w_0()
                        .h(px(24.0))
                        .rounded_md()
                        .border_1()
                        .border_color(if from_invalid { p.danger } else { p.border })
                        .when(from_invalid, |d| d.hover(|s| s.bg(p.danger_bg)))
                        .overflow_hidden()
                        .child(
                            Input::new(state)
                                .small()
                                .appearance(false)
                                .bordered(false)
                                .text_color(if from_invalid { p.danger } else { p.fg }),
                        ),
                );
            }
        } else {
            let label = active
                .map(|a| format!("{} <{}>", a.name, a.email))
                .unwrap_or_else(|| "(no account)".into());
            from_line = from_line.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(p.fg)
                    .child(label),
            );
        }
        from_line = from_line.child(
            div()
                .id("compose-from-plus")
                .flex()
                .items_center()
                .justify_center()
                .w(px(20.0))
                .h(px(20.0))
                .flex_none()
                .rounded_md()
                .bg(p.accent)
                .cursor_pointer()
                .hover(|s| s.bg(p.accent.opacity(0.86)))
                .on_click(cx.listener(|app, _ev, _w, cx| {
                    app.from_menu_open = !app.from_menu_open;
                    cx.notify();
                }))
                .child(
                    div().relative().top(px(2.0)).child(
                        Icon::new(KitIcon::Plus)
                            .size(px(12.0))
                            .text_color(p.accent_fg),
                    ),
                ),
        );
        let mut from_wrap = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .min_w_0()
            .flex_1()
            .child(from_line);
        if let Some(err) = &from_error {
            from_wrap = from_wrap.child(div().text_xs().text_color(p.danger).child(err.clone()));
        }
        if self.state.from_custom {
            from_wrap =
                from_wrap.child(div().text_xs().text_color(p.muted).child(CUSTOM_FROM_WARNING));
        }
        body = body.child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap_2()
                .min_w_0()
                .w_full()
                .child(
                    div()
                        .w(px(60.0))
                        .flex_none()
                        .text_sm()
                        .text_color(p.muted)
                        .child("From:"),
                )
                .child(from_wrap),
        );
        body = body.child(self.field_row("To:", FieldId::ComposeTo, "compose-to", cx));
        let cc_input = match self.inputs.get(&FieldId::ComposeCc) {
            Some(state) => div()
                .id("compose-cc")
                .flex_1()
                .min_w_0()
                .child(Input::new(state))
                .into_any_element(),
            None => div().id("compose-cc").flex_1().into_any_element(),
        };
        body = body.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .w_full()
                .child(
                    div()
                        .w(px(60.0))
                        .flex_none()
                        .text_sm()
                        .text_color(p.muted)
                        .child("Cc:"),
                )
                .child(cc_input)
                .when(!self.state.show_bcc, |d| {
                    d.child(
                        Button::new("compose-show-bcc")
                            .ghost()
                            .small()
                            .label("Bcc")
                            .on_click(cx.listener(|app, _ev, _w, cx| {
                                app.state.show_bcc = true;
                                cx.notify();
                            })),
                    )
                }),
        );
        if self.state.show_bcc {
            body = body.child(self.field_row("Bcc:", FieldId::ComposeBcc, "compose-bcc", cx));
        }
        let templates = load_templates(&self.profile_dir);
        if !templates.is_empty() {
            let mut row = div().flex().flex_row().items_center().gap_2().child(
                div()
                    .w(px(60.0))
                    .flex_none()
                    .text_sm()
                    .text_color(p.muted)
                    .child("Template:"),
            );
            for t in &templates {
                let tmpl = t.clone();
                row = row.child(
                    Button::new(SharedString::from(format!("compose-template-{}", t.name)))
                        .ghost()
                        .label(t.name.clone())
                        .on_click(cx.listener(move |app, _ev, _w, cx| {
                            app.state.apply_template(&tmpl);
                            cx.notify();
                        })),
                );
            }
            body = body.child(row);
        }
        body = body
            .child(self.field_row("Subject:", FieldId::ComposeSubject, "compose-subject", cx))
            .child(div().h(px(1.0)).bg(p.border).my(px(2.0)))
            .child(
                div()
                    .flex_1()
                    .min_h(px(260.0))
                    .child(Textarea::new(&self.body_input).h(px(280.0))),
            );
        if !self.state.attachments.is_empty() {
            body = body.child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child("Attachments"),
            );
            for (i, att) in self.state.attachments.iter().enumerate() {
                let idx = i;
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
                        .child(
                            Button::new(SharedString::from(format!("compose-att-remove-{}", i)))
                                .danger()
                                .label("Remove")
                                .on_click(cx.listener(move |app, _ev, _w, cx| {
                                    if idx < app.state.attachments.len() {
                                        app.state.attachments.remove(idx);
                                    }
                                    cx.notify();
                                })),
                        ),
                );
            }
        }
        let err = if !self.error.is_empty() {
            self.error.clone()
        } else {
            self.state.error.clone()
        };
        if !err.is_empty() {
            body = body.child(
                div()
                    .rounded_md()
                    .bg(p.danger_bg)
                    .px(px(12.0))
                    .py(px(8.0))
                    .text_sm()
                    .text_color(p.danger)
                    .child(err),
            );
        }
        let busy = self.busy;
        let footer = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .px(px(20.0))
            .py(px(12.0))
            .flex_none()
            .border_t_1()
            .border_color(p.border)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .child(
                        Button::new("compose-send")
                            .primary()
                            .disabled(busy)
                            .label(if busy { "Sending…" } else { "Send" })
                            .on_click(cx.listener(|app, _ev, window, cx| {
                                app.action(ComposeAction::Send, window, cx);
                                if app.close_requested {
                                    window.remove_window();
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("compose-draft")
                            .disabled(busy)
                            .label("Save Draft")
                            .on_click(cx.listener(|app, _ev, window, cx| {
                                app.action(ComposeAction::Draft, window, cx);
                                if app.close_requested {
                                    window.remove_window();
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("compose-later")
                            .disabled(busy)
                            .label("Send Later")
                            .on_click(cx.listener(|app, _ev, window, cx| {
                                app.action(ComposeAction::Later, window, cx);
                                if app.close_requested {
                                    window.remove_window();
                                }
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("compose-attach")
                            .label("Attach file")
                            .on_click(cx.listener(|_app, _ev, _w, cx| {
                                run_async_dialog(
                                    cx,
                                    || rfd::FileDialog::new().pick_files(),
                                    |app, paths, cx| {
                                        if let Some(paths) = paths {
                                            for p in paths {
                                                app.state
                                                    .attachments
                                                    .push(ComposeAttachment::from_path(p));
                                            }
                                        }
                                        cx.notify();
                                    },
                                );
                            })),
                    )
                    .child(
                        Button::new("compose-discard")
                            .danger()
                            .label("Discard")
                            .on_click(cx.listener(|app, _ev, window, _cx| {
                                app.close_requested = true;
                                window.remove_window();
                            })),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.fg.opacity(0.68))
                    .child(format!(
                        "{} sends. Bcc recipients are not shown to other recipients.",
                        if cfg!(target_os = "macos") { "Cmd+Enter" } else { "Ctrl+Enter" }
                    )),
            );
        let mut root = div()
            .id("compose-root")
            .relative()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|app, ev: &KeyDownEvent, window, cx| {
                let ks = &ev.keystroke;
                let cmd = ks.modifiers.control || ks.modifiers.platform || ks.modifiers.secondary(cx);
                if cmd && ks.key == "enter" {
                    app.action(ComposeAction::Send, window, cx);
                    if app.close_requested {
                        window.remove_window();
                    }
                    cx.notify();
                } else if ks.key == "escape" {
                    if app.from_menu_open {
                        app.from_menu_open = false;
                        cx.notify();
                    } else {
                        app.close_requested = true;
                        window.remove_window();
                    }
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(p.surface)
            .text_color(p.fg)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(16.0))
                    .h(px(44.0))
                    .flex_none()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.fg)
                            .child("New Message"),
                    ),
            )
            .child(body)
            .child(footer);
        if self.from_menu_open {
            root = root.child(
                div()
                    .id("compose-from-backdrop")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|app, _ev, _w, cx| {
                            app.from_menu_open = false;
                            cx.notify();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|app, _ev, _w, cx| {
                            app.from_menu_open = false;
                            cx.notify();
                        }),
                    )
                    .child(self.from_dropdown(cx)),
            );
        }
        root.into_any_element()
    }

    fn from_dropdown(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let mut menu = div()
            .id("compose-from-menu")
            .absolute()
            .top(px(80.0))
            .left(px(80.0))
            .w(px(280.0))
            .flex()
            .flex_col()
            .gap(px(1.0))
            .p(px(3.0))
            .rounded_md()
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .shadow_2xl()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_ev, _w, cx| cx.stop_propagation());
        for a in &self.profile.accounts {
            let aid = a.id.clone();
            let active = !self.state.from_custom && self.state.account_id == a.id;
            let mut item = div()
                .id(SharedString::from(format!("from-identity-{}", a.id)))
                .flex()
                .flex_col()
                .gap(px(0.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded_md()
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .on_click(cx.listener(move |app, _ev, _w, cx| {
                    app.state.account_id = aid.clone();
                    app.state.from_custom = false;
                    app.from_menu_open = false;
                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(if active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(p.fg)
                                .child(a.name.clone()),
                        )
                        .when(active, |d| {
                            d.child(
                                Icon::new(KitIcon::Check)
                                    .size(px(12.0))
                                    .text_color(p.accent),
                            )
                        }),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(p.muted)
                        .child(a.email.clone()),
                );
            if active {
                item = item.bg(p.accent.opacity(0.12));
            }
            menu = menu.child(item);
        }
        menu = menu
            .child(
                div()
                    .id("from-identity-custom")
                    .flex()
                    .flex_col()
                    .gap(px(0.0))
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(|app, _ev, window, cx| {
                        app.state.from_custom = true;
                        app.from_menu_open = false;
                        if let Some(input) = app.inputs.get(&FieldId::ComposeFrom) {
                            input.update(cx, |s, cx| s.focus(window, cx));
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.fg)
                            .child("Custom"),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(p.muted)
                            .child("Type another sender address"),
                    ),
            );
        menu.into_any_element()
    }

    fn sync_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (field, state) in &self.inputs {
            let want = match field {
                FieldId::ComposeFrom => &self.state.custom_from,
                FieldId::ComposeTo => &self.state.to,
                FieldId::ComposeCc => &self.state.cc,
                FieldId::ComposeBcc => &self.state.bcc,
                _ => &self.state.subject,
            };
            if state.read(cx).value().as_ref() != want.as_str() {
                let want = want.clone();
                state.update(cx, |s, cx| s.set_value(want, window, cx));
            }
        }
        if self.body_input.read(cx).value().as_ref() != self.state.body.as_str() {
            let want = self.state.body.clone();
            self.body_input
                .update(cx, |s, cx| s.set_value(want, window, cx));
        }
    }
}

impl Render for ComposeWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.close_requested {
            window.remove_window();
        }
        self.sync_inputs(window, cx);
        self.render_inner(window, cx)
    }
}
