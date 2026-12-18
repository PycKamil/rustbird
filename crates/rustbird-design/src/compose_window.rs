// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Separate compose window (Thunderbird opens a new message in its own
//! window rather than an overlay).

use super::*;

#[allow(clippy::too_many_arguments)]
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
    recipients: HashMap<FieldId, Vec<MailAddress>>,
    recipient_drafts: HashMap<FieldId, String>,
    recipient_errors: HashMap<FieldId, String>,
    /// 0 = edit, 1 = side-by-side split preview, 2 = full preview.
    preview_mode: u8,
    address_book: AddressBook,
    undo_stack: Vec<(String, std::ops::Range<usize>)>,
    redo_stack: Vec<(String, std::ops::Range<usize>)>,
    chip_focus: Option<(FieldId, usize)>,
    dirty_flag: bool,
    last_autosave: std::time::Instant,
    confirm_discard: bool,
    allow_close: bool,
}

fn is_recipient_field(field: FieldId) -> bool {
    matches!(
        field,
        FieldId::ComposeTo | FieldId::ComposeCc | FieldId::ComposeBcc
    )
}

impl Focusable for ComposeWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ComposeWindow {
    #[allow(clippy::too_many_arguments)]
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
                FieldId::ComposeTo | FieldId::ComposeCc | FieldId::ComposeBcc => String::new(),
                _ => state.subject.clone(),
            };
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(field.placeholder())
                    .default_value(value)
            });
            let sub = cx.subscribe(&input, move |app, input, ev: &InputEvent, cx| {
                match ev {
                    InputEvent::Change => {
                        let text = input.read(cx).value().to_string();
                        if is_recipient_field(field) {
                            app.on_recipient_change(field, text);
                        } else {
                            app.store_field(field, text);
                        }
                    }
                    InputEvent::PressEnter { .. } if is_recipient_field(field) => {
                        app.commit_recipient_draft(field);
                    }
                    InputEvent::Blur if is_recipient_field(field) => {
                        let has_draft = app
                            .recipient_drafts
                            .get(&field)
                            .is_some_and(|t| !t.trim().is_empty());
                        if has_draft {
                            app.commit_recipient_draft(field);
                        }
                    }
                    _ => {}
                }
                cx.notify();
            });
            inputs.insert(field, input);
            subs.push(sub);
        }
        let mut recipients: HashMap<FieldId, Vec<MailAddress>> = HashMap::new();
        for (field, text) in [
            (FieldId::ComposeTo, &state.to),
            (FieldId::ComposeCc, &state.cc),
            (FieldId::ComposeBcc, &state.bcc),
        ] {
            recipients.insert(field, rustbird_mime::parse_address_list(text));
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
        let address_book = AddressBook::load(&profile_dir);
        let window_weak = cx.weak_entity();
        window.on_window_should_close(cx, move |_window, cx| {
            window_weak
                .update(cx, |app, cx| {
                    if app.allow_close || !app.has_content() {
                        true
                    } else {
                        app.confirm_discard = true;
                        app.autosave_now();
                        cx.notify();
                        false
                    }
                })
                .unwrap_or(true)
        });
        let has_preloaded = !state.body.trim().is_empty()
            || !state.subject.trim().is_empty()
            || !state.to.trim().is_empty()
            || !state.cc.trim().is_empty()
            || !state.bcc.trim().is_empty()
            || !state.attachments.is_empty();
        let window_view = ComposeWindow {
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
            recipients,
            recipient_drafts: HashMap::new(),
            recipient_errors: HashMap::new(),
            preview_mode: 0,
            address_book,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            chip_focus: None,
            dirty_flag: has_preloaded,
            last_autosave: std::time::Instant::now(),
            confirm_discard: false,
            allow_close: false,
        };
        // Periodic autosave catches edits even when the window is idle.
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(3))
                .await;
            let alive = this
                .update(cx, |app, cx| {
                    if app.dirty_flag && app.has_content() {
                        app.autosave_now();
                        cx.notify();
                    }
                    !app.allow_close
                })
                .unwrap_or(false);
            if !alive {
                break;
            }
        })
        .detach();
        window_view
    }

    fn has_content(&self) -> bool {
        !self.state.body.trim().is_empty()
            || !self.state.subject.trim().is_empty()
            || self.recipients.values().any(|list| !list.is_empty())
            || self.recipient_drafts.values().any(|t| !t.trim().is_empty())
            || !self.state.custom_from.trim().is_empty()
            || !self.state.attachments.is_empty()
    }

    fn mark_dirty(&mut self) {
        self.dirty_flag = true;
        self.error.clear();
    }

    fn autosave_now(&mut self) {
        if !self.has_content() {
            return;
        }
        self.sync_recipient_state_for_all();
        if self.state.save_autosave(&self.profile_dir).is_ok() {
            self.last_autosave = std::time::Instant::now();
        }
    }

    fn maybe_autosave(&mut self) {
        if self.dirty_flag
            && self.last_autosave.elapsed() >= std::time::Duration::from_secs(3)
            && self.has_content()
        {
            self.autosave_now();
        }
    }

    fn sync_recipient_state_for_all(&mut self) {
        for field in [FieldId::ComposeTo, FieldId::ComposeCc, FieldId::ComposeBcc] {
            self.sync_recipient_state(field);
        }
    }

    fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.allow_close || !self.has_content() {
            self.allow_close = true;
            window.remove_window();
            return;
        }
        self.confirm_discard = true;
        self.autosave_now();
        cx.notify();
    }

    fn focused_recipient_field(&self, window: &Window, cx: &App) -> Option<FieldId> {
        [FieldId::ComposeTo, FieldId::ComposeCc, FieldId::ComposeBcc]
            .into_iter()
            .find(|field| {
                self.inputs
                    .get(field)
                    .is_some_and(|state| state.read(cx).focus_handle(cx).is_focused(window))
            })
    }

    fn recipient_list_len(&self, field: FieldId) -> usize {
        self.recipients.get(&field).map(|l| l.len()).unwrap_or(0)
    }

    fn contact_suggestions(&self, field: FieldId) -> Vec<(String, String, Option<String>)> {
        let draft = self
            .recipient_drafts
            .get(&field)
            .map(|t| t.trim().trim_matches(|c| c == ',' || c == ';'))
            .unwrap_or("");
        if draft.is_empty()
            || draft.contains('<')
            || draft.contains('@') && draft.matches('@').count() > 1
        {
            return Vec::new();
        }
        let q = draft.to_ascii_lowercase();
        let mut out = Vec::new();
        for c in &self.address_book.contacts {
            if c.name.to_ascii_lowercase().contains(&q)
                || c.emails.iter().any(|e| e.to_ascii_lowercase().contains(&q))
            {
                for e in &c.emails {
                    if !self
                        .recipients
                        .get(&field)
                        .is_some_and(|l| l.iter().any(|a| a.email.eq_ignore_ascii_case(e)))
                    {
                        out.push((
                            c.name.clone(),
                            e.clone(),
                            (!c.name.is_empty()).then(|| c.name.clone()),
                        ));
                    }
                    if out.len() >= 5 {
                        return out;
                    }
                }
            }
        }
        out
    }

    fn apply_contact_suggestion(&mut self, field: FieldId, name: String, email: String) {
        let addr = MailAddress {
            name: if name.trim().is_empty() {
                None
            } else {
                Some(name)
            },
            email,
        };
        self.add_recipient(field, addr);
        self.recipient_drafts.insert(field, String::new());
        self.mark_dirty();
    }

    fn push_history(&mut self, text: &str, sel: &std::ops::Range<usize>) {
        self.undo_stack.push((text.to_string(), sel.clone()));
        if self.undo_stack.len() > 100 {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    fn restore_history(&mut self, window: &mut Window, cx: &mut Context<Self>, undo: bool) {
        let Some((text, range)) = (if undo {
            self.undo_stack.pop()
        } else {
            self.redo_stack.pop()
        }) else {
            return;
        };
        let current_text = self.body_input.read(cx).value().to_string();
        let current_sel = self.body_input.read(cx).selected_range();
        if undo {
            self.redo_stack.push((current_text, current_sel));
        } else {
            self.undo_stack.push((current_text, current_sel));
        }
        let input = self.body_input.clone();
        let text_for_state = text.clone();
        let range_for_state = range.clone();
        input.update(cx, |state, cx| {
            state.replace_all(text, window, cx);
            state.set_selected_range(range_for_state, cx);
            state.focus(window, cx);
        });
        self.state.body = text_for_state;
        self.mark_dirty();
        cx.notify();
    }

    fn add_attachment_paths(&mut self, paths: &[PathBuf]) -> bool {
        let mut any = false;
        for p in paths {
            match self.state.add_file_attachment(p.clone()) {
                Ok(()) => any = true,
                Err(e) => self.error = e,
            }
        }
        if any {
            self.mark_dirty();
        }
        any
    }

    fn add_clipboard_attachments(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(item) = cx.read_from_clipboard() else {
            return false;
        };
        let mut handled = false;
        let mut image_counter = 0usize;
        for entry in item.entries() {
            match entry {
                gpui::ClipboardEntry::ExternalPaths(paths) => {
                    if self.add_attachment_paths(paths.paths()) {
                        handled = true;
                    }
                }
                gpui::ClipboardEntry::Image(image) => {
                    let dir = self.profile_dir.join("draft-attachments");
                    let _ = std::fs::create_dir_all(&dir);
                    loop {
                        image_counter += 1;
                        let name = format!(
                            "pasted-image-{}-{}.{}",
                            rustbird_mime::now_unix(),
                            image_counter,
                            image.format.extension()
                        );
                        let path = dir.join(name);
                        if path.exists() {
                            continue;
                        }
                        if std::fs::write(&path, &image.bytes).is_ok() {
                            match self.state.add_file_attachment(path) {
                                Ok(()) => {
                                    handled = true;
                                    self.mark_dirty();
                                }
                                Err(e) => self.error = e,
                            }
                        }
                        break;
                    }
                }
                gpui::ClipboardEntry::String(_) => {}
            }
        }
        if handled {
            self.error.clear();
            cx.notify();
        }
        handled
    }

    fn sync_recipient_state(&mut self, field: FieldId) {
        let text = self
            .recipients
            .get(&field)
            .map(|list| format_addresses(list))
            .unwrap_or_default();
        match field {
            FieldId::ComposeTo => self.state.to = text,
            FieldId::ComposeCc => self.state.cc = text,
            FieldId::ComposeBcc => self.state.bcc = text,
            _ => {}
        }
    }

    fn add_recipient(&mut self, field: FieldId, addr: MailAddress) -> bool {
        let list = self.recipients.entry(field).or_default();
        if list
            .iter()
            .any(|a| a.email.eq_ignore_ascii_case(&addr.email))
        {
            self.recipient_errors
                .insert(field, format!("{} is already added.", addr.email));
            return false;
        }
        list.push(addr);
        self.sync_recipient_state(field);
        self.mark_dirty();
        true
    }

    fn remove_recipient(&mut self, field: FieldId, idx: usize) {
        if let Some(list) = self.recipients.get_mut(&field) {
            if idx < list.len() {
                list.remove(idx);
            }
        }
        self.sync_recipient_state(field);
        self.recipient_errors.remove(&field);
        if let Some((f, i)) = self.chip_focus {
            if f == field {
                let len = self.recipient_list_len(field);
                self.chip_focus = if len == 0 {
                    None
                } else {
                    Some((field, i.min(len - 1)))
                };
            }
        }
        self.mark_dirty();
    }

    fn on_recipient_change(&mut self, field: FieldId, mut text: String) {
        self.recipient_errors.remove(&field);
        self.error.clear();
        self.chip_focus = None;
        self.dirty_flag = true;
        while let Some(pos) = text.find([',', ';', '\n']) {
            let head = text[..pos].trim().to_string();
            let rest = text[pos + 1..].to_string();
            if head.is_empty() {
                text = rest;
                continue;
            }
            match parse_recipient(&head) {
                Ok(addr) => {
                    self.add_recipient(field, addr);
                    text = rest;
                }
                Err(e) => {
                    self.recipient_errors.insert(field, e);
                    self.recipient_drafts.insert(field, text);
                    return;
                }
            }
        }
        self.recipient_drafts.insert(field, text);
    }

    fn commit_recipient_draft(&mut self, field: FieldId) {
        let draft = self
            .recipient_drafts
            .get(&field)
            .cloned()
            .unwrap_or_default();
        let trimmed = draft.trim();
        if trimmed.is_empty() {
            self.recipient_errors.remove(&field);
            return;
        }
        match parse_recipient_list(trimmed) {
            Ok(list) => {
                let mut ok = true;
                for addr in list {
                    if !self.add_recipient(field, addr) {
                        ok = false;
                    }
                }
                if ok {
                    self.recipient_errors.remove(&field);
                }
                self.recipient_drafts.insert(field, String::new());
                self.mark_dirty();
            }
            Err(e) => {
                self.recipient_errors.insert(field, e);
            }
        }
    }

    fn commit_all_recipient_drafts(&mut self) {
        for field in [FieldId::ComposeTo, FieldId::ComposeCc, FieldId::ComposeBcc] {
            self.commit_recipient_draft(field);
        }
    }

    fn store_field(&mut self, field: FieldId, text: String) {
        self.mark_dirty();
        self.chip_focus = None;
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

    fn recipient_row(
        &self,
        label: &str,
        field: FieldId,
        _id: &'static str,
        bcc_toggle: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        let error = self.recipient_errors.get(&field).cloned();
        let mut chips = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(4.0))
            .flex_1()
            .min_w_0()
            .min_h(px(30.0))
            .px(px(6.0))
            .py(px(3.0))
            .rounded_md()
            .border_1()
            .border_color(if error.is_some() { p.danger } else { p.border })
            .bg(p.surface);
        if let Some(list) = self.recipients.get(&field) {
            for (i, addr) in list.iter().enumerate() {
                let idx = i;
                let field_copy = field;
                let chip_label = addr.to_string();
                let full_addr = format!("{} <{}>", addr.name.as_deref().unwrap_or(""), addr.email);
                let focused = self.chip_focus == Some((field, i));
                chips = chips.child(
                    div()
                        .id(SharedString::from(format!(
                            "recipient-chip-{:?}-{}",
                            field, i
                        )))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(3.0))
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(if focused {
                            p.accent
                        } else {
                            p.accent.opacity(0.0)
                        })
                        .bg(p.accent.opacity(0.14))
                        .text_size(px(12.0))
                        .text_color(p.fg)
                        .cursor_pointer()
                        .tooltip(move |window, cx| {
                            Tooltip::new(full_addr.clone()).build(window, cx)
                        })
                        .on_click(cx.listener(move |app, _ev, window, cx| {
                            app.chip_focus = Some((field_copy, idx));
                            window.focus(&app.focus_handle, cx);
                            cx.notify();
                        }))
                        .child(div().max_w(px(220.0)).truncate().child(chip_label))
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "recipient-chip-remove-{:?}-{}",
                                    field, i
                                )))
                                .flex()
                                .items_center()
                                .justify_center()
                                .w(px(14.0))
                                .h(px(14.0))
                                .rounded_full()
                                .cursor_pointer()
                                .hover(|s| s.bg(p.hover))
                                .on_click(cx.listener(move |app, _ev, _w, cx| {
                                    app.remove_recipient(field_copy, idx);
                                    cx.notify();
                                }))
                                .child(Icon::new(KitIcon::X).size(px(10.0)).text_color(p.muted)),
                        ),
                );
            }
        }
        if let Some(state) = self.inputs.get(&field) {
            chips = chips.child(
                div()
                    .flex_1()
                    .min_w(px(120.0))
                    .child(Input::new(state).small().appearance(false).bordered(false)),
            );
        }
        let suggestions = self.contact_suggestions(field);
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .flex_1()
            .min_w_0()
            .child(chips);
        if !suggestions.is_empty() {
            let mut list = div()
                .flex()
                .flex_col()
                .gap(px(1.0))
                .rounded_md()
                .border_1()
                .border_color(p.border)
                .bg(p.surface)
                .px(px(4.0))
                .py(px(3.0));
            for (name, email, opt_name) in suggestions {
                let email_click = email.clone();
                let name_click = opt_name.unwrap_or_else(|| name.clone());
                let label = if name.trim().is_empty() {
                    email.clone()
                } else {
                    format!("{} <{}>", name, email)
                };
                list = list.child(
                    div()
                        .id(SharedString::from(format!(
                            "recipient-suggestion-{:?}-{}",
                            field, email_click
                        )))
                        .px(px(6.0))
                        .py(px(3.0))
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover))
                        .text_xs()
                        .text_color(p.fg)
                        .child(label)
                        .on_click(cx.listener(move |app, _ev, _w, cx| {
                            app.apply_contact_suggestion(
                                field,
                                name_click.clone(),
                                email_click.clone(),
                            );
                            cx.notify();
                        })),
                );
            }
            col = col.child(list);
        }
        if let Some(err) = error {
            col = col.child(div().text_xs().text_color(p.danger).child(err));
        } else if let Some(draft) = self
            .recipient_drafts
            .get(&field)
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
        {
            if let Ok(list) = parse_recipient_list(draft) {
                col = col.child(div().text_xs().text_color(p.muted).child(format!(
                    "Press Enter or comma to add {}",
                    format_addresses(&list)
                )));
            }
        }
        let mut row = div()
            .flex()
            .flex_row()
            .items_start()
            .gap_2()
            .w_full()
            .child(
                div()
                    .w(px(60.0))
                    .flex_none()
                    .pt(px(5.0))
                    .text_sm()
                    .text_color(p.muted)
                    .child(label.to_string()),
            )
            .child(col);
        if bcc_toggle && !self.state.show_bcc {
            row = row.child(
                div().pt(px(4.0)).flex_none().child(
                    Button::new("compose-show-bcc")
                        .ghost()
                        .small()
                        .label("Bcc")
                        .on_click(cx.listener(|app, _ev, _w, cx| {
                            app.state.show_bcc = true;
                            cx.notify();
                        })),
                ),
            );
        }
        row.into_any_element()
    }

    fn apply_body_format(
        &mut self,
        format: BodyFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.body_input.clone();
        let (old_text, old_sel) = {
            let st = input.read(cx);
            (st.value().to_string(), st.selected_range())
        };
        self.push_history(&old_text, &old_sel);
        let mut new_body = String::new();
        input.update(cx, |state, cx| {
            let text = state.value().to_string();
            let sel = state.selected_range();
            let (new_text, new_range) = apply_body_format(&text, sel, format);
            state.replace_all(new_text.clone(), window, cx);
            state.set_selected_range(new_range, cx);
            state.focus(window, cx);
            new_body = new_text;
        });
        self.state.body = new_body;
        self.mark_dirty();
        cx.notify();
    }

    fn undo_format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.restore_history(window, cx, true);
    }

    fn redo_format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.restore_history(window, cx, false);
    }

    fn format_button(
        &self,
        id: &'static str,
        icon: KitIcon,
        tooltip: &'static str,
        format: BodyFormat,
        active: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let btn = Button::new(id)
            .small()
            .when(active, |b| b.primary())
            .when(!active, |b| b.ghost())
            .icon(Icon::new(icon).size(px(14.0)))
            .tooltip(tooltip)
            .disabled(self.preview_mode == 2)
            .on_click(cx.listener(move |app, _ev, window, cx| {
                app.apply_body_format(format, window, cx);
            }));
        div().flex_none().child(btn).into_any_element()
    }

    fn formatting_toolbar(
        &self,
        active: &[BodyFormat],
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        let is = |f: BodyFormat| active.contains(&f);
        let mut bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .w_full()
            .flex_none();
        for (id, icon, tip, fmt) in [
            ("fmt-bold", KitIcon::Bold, "Bold (Ctrl+B)", BodyFormat::Bold),
            (
                "fmt-italic",
                KitIcon::Italic,
                "Italic (Ctrl+I)",
                BodyFormat::Italic,
            ),
            (
                "fmt-underline",
                KitIcon::Underline,
                "Underline (Ctrl+U)",
                BodyFormat::Underline,
            ),
            (
                "fmt-strike",
                KitIcon::Strikethrough,
                "Strikethrough",
                BodyFormat::Strike,
            ),
        ] {
            bar = bar.child(self.format_button(id, icon, tip, fmt, is(fmt), cx));
        }
        bar = bar
            .child(
                div()
                    .w(px(1.0))
                    .h(px(18.0))
                    .bg(p.border)
                    .mx(px(3.0))
                    .flex_none(),
            )
            .child(self.format_button(
                "fmt-bullets",
                KitIcon::List,
                "Bulleted list",
                BodyFormat::BulletList,
                is(BodyFormat::BulletList),
                cx,
            ))
            .child(self.format_button(
                "fmt-numbered",
                KitIcon::ListOrdered,
                "Numbered list",
                BodyFormat::NumberedList,
                is(BodyFormat::NumberedList),
                cx,
            ))
            .child(self.format_button(
                "fmt-quote",
                KitIcon::Quote,
                "Quote",
                BodyFormat::Quote,
                is(BodyFormat::Quote),
                cx,
            ))
            .child(self.format_button(
                "fmt-link",
                KitIcon::Link,
                "Insert link",
                BodyFormat::Link,
                false,
                cx,
            ))
            .child(self.format_button(
                "fmt-indent",
                KitIcon::ListIndentIncrease,
                "Increase indent",
                BodyFormat::Indent,
                false,
                cx,
            ))
            .child(self.format_button(
                "fmt-outdent",
                KitIcon::ListIndentDecrease,
                "Decrease indent",
                BodyFormat::Outdent,
                false,
                cx,
            ));
        // Undo/redo are enabled based on formatting history.
        let undo_enabled = !self.undo_stack.is_empty() && self.preview_mode != 2;
        let redo_enabled = !self.redo_stack.is_empty() && self.preview_mode != 2;
        bar = bar
            .child(
                Button::new("fmt-undo")
                    .ghost()
                    .small()
                    .disabled(!undo_enabled)
                    .icon(Icon::new(KitIcon::Undo).size(px(14.0)))
                    .tooltip("Undo formatting (Ctrl+Z)")
                    .on_click(cx.listener(|app, _ev, window, cx| {
                        app.undo_format(window, cx);
                    })),
            )
            .child(
                Button::new("fmt-redo")
                    .ghost()
                    .small()
                    .disabled(!redo_enabled)
                    .icon(Icon::new(KitIcon::Redo).size(px(14.0)))
                    .tooltip("Redo formatting (Ctrl+Shift+Z / Ctrl+Y)")
                    .on_click(cx.listener(|app, _ev, window, cx| {
                        app.redo_format(window, cx);
                    })),
            )
            .child(self.format_button(
                "fmt-clear",
                KitIcon::RemoveFormatting,
                "Clear formatting",
                BodyFormat::Clear,
                false,
                cx,
            ))
            .child(div().flex_1())
            .child(
                Button::new("compose-preview-toggle")
                    .ghost()
                    .small()
                    .label(match self.preview_mode {
                        0 => "Split preview",
                        1 => "Full preview",
                        _ => "Edit",
                    })
                    .on_click(cx.listener(|app, _ev, _w, cx| {
                        app.preview_mode = (app.preview_mode + 1) % 3;
                        app.mark_dirty();
                        cx.notify();
                    })),
            );
        bar.into_any_element()
    }

    fn action(&mut self, action: ComposeAction, _window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        load_profile_env(&self.profile_dir);
        self.commit_all_recipient_drafts();
        if let Some(field) = [FieldId::ComposeTo, FieldId::ComposeCc, FieldId::ComposeBcc]
            .into_iter()
            .find(|f| self.recipient_errors.contains_key(f))
        {
            if let Some(err) = self.recipient_errors.get(&field).cloned() {
                self.error = err;
                return;
            }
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
            self.error = "Add at least one valid recipient in To:".into();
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
            ComposeAction::Later => {
                match rustbird_app::send::queue_outbox(&self.store, &account, &raw) {
                    Ok(_) => {
                        self.finish("Queued in Outbox (Send Later)");
                    }
                    Err(e) => self.error = format!("Queue failed: {}", e),
                }
            }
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
                        sync_account: None,
                        sync_errors: Vec::new(),
                        attempted_accounts: Vec::new(),
                        details: Vec::new(),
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
                                        let msg =
                                            res.text.trim_start_matches("OK:").trim().to_string();
                                        app.finish(&msg);
                                    } else {
                                        app.error =
                                            res.text.trim_start_matches("ERR:").trim().to_string();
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
        ComposeState::clear_autosave(&self.profile_dir);
        self.dirty_flag = false;
        self.allow_close = true;
        self.dirty.store(true, Ordering::SeqCst);
        if let Ok(mut slot) = self.status.lock() {
            *slot = Some(status.to_string());
        }
        self.close_requested = true;
    }

    fn render_inner(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        self.maybe_autosave();
        let p = palette(cx);
        let mut body = div()
            .id("compose-fields")
            .flex()
            .flex_col()
            .gap_2()
            .px(px(12.0))
            .pt(px(10.0))
            .pb(px(6.0))
            .flex_none();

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
                .relative()
                .top(px(2.0))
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
                    Icon::new(KitIcon::Plus)
                        .size(px(12.0))
                        .text_color(p.accent_fg),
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
            from_wrap = from_wrap.child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child(CUSTOM_FROM_WARNING),
            );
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
        body = body.child(self.recipient_row("To:", FieldId::ComposeTo, "compose-to", false, cx));
        body = body.child(self.recipient_row("Cc:", FieldId::ComposeCc, "compose-cc", true, cx));
        if self.state.show_bcc {
            body = body.child(self.recipient_row(
                "Bcc:",
                FieldId::ComposeBcc,
                "compose-bcc",
                false,
                cx,
            ));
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
                            app.mark_dirty();
                            cx.notify();
                        })),
                );
            }
            body = body.child(row);
        }
        body =
            body.child(self.field_row("Subject:", FieldId::ComposeSubject, "compose-subject", cx));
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
                let mut att_row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .rounded_md()
                    .border_1()
                    .border_color(p.border)
                    .bg(p.soft)
                    .px(px(12.0))
                    .py(px(6.0));
                if att.is_image() {
                    if let Some(path) = att.file_path() {
                        let img_el = img(path.clone())
                            .w(px(38.0))
                            .h(px(38.0))
                            .rounded_md()
                            .object_fit(ObjectFit::Cover)
                            .border_1()
                            .border_color(p.border);
                        att_row = att_row.child(img_el);
                    }
                }
                att_row = att_row
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .text_color(p.fg)
                            .child(format!(
                                "{} ({} · {})",
                                att.filename().unwrap_or("(unnamed)"),
                                att.content_type(),
                                fmt_size(att.size())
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
                                app.mark_dirty();
                                cx.notify();
                            })),
                    );
                body = body.child(att_row);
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
        let (body_text, body_sel) = {
            let st = self.body_input.read(cx);
            (st.value().to_string(), st.selected_range())
        };
        let active = active_formats(&body_text, body_sel);
        let preview_el = |id: &'static str| -> gpui::AnyElement {
            let html = body_to_html(&self.state.body);
            div()
                .id(id)
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scroll()
                .rounded_md()
                .border_1()
                .border_color(p.border)
                .bg(p.surface)
                .p(px(10.0))
                .child(
                    gpui_base::TextView::html(id, SharedString::from(html))
                        .selectable(true)
                        .style(
                            gpui_base::TextViewStyle::from_theme(&gpui_base::Theme::global(cx))
                                .with_foreground(p.fg)
                                .with_muted_foreground(p.muted)
                                .with_border(p.border)
                                .with_link(p.accent)
                                .with_paragraph_gap(gpui::rems(0.35)),
                        ),
                )
                .into_any_element()
        };
        let editor_el = || -> gpui::AnyElement {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(Textarea::new(&self.body_input).w_full().h_full())
                .into_any_element()
        };
        let editor_area: gpui::AnyElement = match self.preview_mode {
            2 => preview_el("compose-preview"),
            1 => div()
                .flex()
                .flex_row()
                .gap_2()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(editor_el())
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(preview_el("compose-split-preview")),
                )
                .into_any_element(),
            _ => editor_el(),
        };
        let content = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(body)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .flex_1()
                    .min_h(px(140.0))
                    .w_full()
                    .px(px(12.0))
                    .pb(px(10.0))
                    .child(self.formatting_toolbar(&active, cx))
                    .child(editor_area),
            );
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
                    .child(Button::new("compose-attach").label("Attach file").on_click(
                        cx.listener(|_app, _ev, _w, cx| {
                            run_async_dialog(
                                cx,
                                || rfd::FileDialog::new().pick_files(),
                                |app, paths, cx| {
                                    if let Some(paths) = paths {
                                        app.add_attachment_paths(&paths);
                                    }
                                    cx.notify();
                                },
                            );
                        }),
                    ))
                    .child(
                        Button::new("compose-discard")
                            .danger()
                            .label("Discard")
                            .on_click(cx.listener(|app, _ev, window, cx| {
                                app.request_close(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.fg.opacity(0.68))
                    .child(format!(
                        "{} sends. Bcc recipients are not shown to other recipients.",
                        if cfg!(target_os = "macos") {
                            "Cmd+Enter"
                        } else {
                            "Ctrl+Enter"
                        }
                    )),
            );
        let mut root = div()
            .id("compose-root")
            .relative()
            .track_focus(&self.focus_handle)
            .on_drop(cx.listener(|app, paths: &gpui::ExternalPaths, _w, cx| {
                if app.add_attachment_paths(paths.paths()) {
                    cx.notify();
                }
            }))
            .on_key_down(cx.listener(|app, ev: &KeyDownEvent, window, cx| {
                let ks = &ev.keystroke;
                let cmd =
                    ks.modifiers.control || ks.modifiers.platform || ks.modifiers.secondary(cx);
                let shift = ks.modifiers.shift;
                if cmd && ks.key == "enter" {
                    app.action(ComposeAction::Send, window, cx);
                    if app.close_requested {
                        window.remove_window();
                    }
                    cx.notify();
                } else if cmd && ks.key == "v" {
                    let handled = app.add_clipboard_attachments(cx);
                    if handled {
                        cx.stop_propagation();
                    }
                } else if cmd && ks.key == "z" && app.focused_recipient_field(window, cx).is_none()
                {
                    if shift {
                        app.redo_format(window, cx);
                    } else {
                        app.undo_format(window, cx);
                    }
                    cx.stop_propagation();
                } else if cmd && ks.key == "y" {
                    app.redo_format(window, cx);
                    cx.stop_propagation();
                } else if cmd && ks.key == "b" {
                    app.apply_body_format(BodyFormat::Bold, window, cx);
                } else if cmd && ks.key == "i" {
                    app.apply_body_format(BodyFormat::Italic, window, cx);
                } else if cmd && ks.key == "u" {
                    app.apply_body_format(BodyFormat::Underline, window, cx);
                } else if let Some((field, idx)) = app.chip_focus {
                    let len = app.recipient_list_len(field);
                    match ks.key.as_str() {
                        "backspace" | "delete" => {
                            app.remove_recipient(field, idx);
                            cx.stop_propagation();
                        }
                        "left" => {
                            if idx > 0 {
                                app.chip_focus = Some((field, idx - 1));
                            }
                            cx.stop_propagation();
                        }
                        "right" => {
                            if idx + 1 < len {
                                app.chip_focus = Some((field, idx + 1));
                            } else {
                                app.chip_focus = None;
                                if let Some(input) = app.inputs.get(&field) {
                                    input.update(cx, |s, cx| s.focus(window, cx));
                                }
                            }
                            cx.stop_propagation();
                        }
                        "escape" => {
                            app.chip_focus = None;
                            cx.stop_propagation();
                        }
                        _ => {
                            app.chip_focus = None;
                        }
                    }
                    cx.notify();
                } else if ks.key == "backspace" {
                    if let Some(field) = app.focused_recipient_field(window, cx) {
                        let draft = app
                            .recipient_drafts
                            .get(&field)
                            .cloned()
                            .unwrap_or_default();
                        let empty = draft.is_empty()
                            && app
                                .inputs
                                .get(&field)
                                .is_some_and(|s| s.read(cx).value().trim().is_empty());
                        let len = app.recipient_list_len(field);
                        if empty && len > 0 {
                            app.remove_recipient(field, len - 1);
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }
                } else if ks.key == "left" {
                    if let Some(field) = app.focused_recipient_field(window, cx) {
                        let draft = app
                            .recipient_drafts
                            .get(&field)
                            .cloned()
                            .unwrap_or_default();
                        let empty = draft.is_empty()
                            && app
                                .inputs
                                .get(&field)
                                .is_some_and(|s| s.read(cx).value().is_empty());
                        let len = app.recipient_list_len(field);
                        if empty && len > 0 {
                            app.chip_focus = Some((field, len - 1));
                            window.focus(&app.focus_handle, cx);
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }
                } else if ks.key == "escape" {
                    if app.confirm_discard {
                        app.confirm_discard = false;
                        cx.notify();
                    } else if app.from_menu_open {
                        app.from_menu_open = false;
                        cx.notify();
                    } else if app.chip_focus.is_some() {
                        app.chip_focus = None;
                        cx.notify();
                    } else {
                        app.request_close(window, cx);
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
            .child(content)
            .child(footer);
        if self.confirm_discard {
            root = root.child(
                div()
                    .id("compose-discard-backdrop")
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
                            .flex()
                            .flex_col()
                            .gap_3()
                            .w(px(440.0))
                            .rounded_lg()
                            .bg(p.surface)
                            .border_1()
                            .border_color(p.border)
                            .shadow_2xl()
                            .p_5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.fg)
                                    .child("Save this draft before closing?"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("This message has unsent changes. Drafts are autosaved encrypted in your profile and restored next time you open a new message."),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        Button::new("compose-confirm-save")
                                            .primary()
                                            .disabled(busy)
                                            .label("Save Draft")
                                            .on_click(cx.listener(|app, _ev, window, cx| {
                                                app.confirm_discard = false;
                                                app.action(ComposeAction::Draft, window, cx);
                                                if app.close_requested {
                                                    window.remove_window();
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("compose-confirm-keep")
                                            .label("Keep autosaved")
                                            .on_click(cx.listener(|app, _ev, window, cx| {
                                                app.autosave_now();
                                                app.confirm_discard = false;
                                                app.allow_close = true;
                                                window.remove_window();
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("compose-confirm-discard")
                                            .danger()
                                            .label("Discard")
                                            .on_click(cx.listener(|app, _ev, window, cx| {
                                                ComposeState::clear_autosave(&app.profile_dir);
                                                app.confirm_discard = false;
                                                app.allow_close = true;
                                                app.close_requested = true;
                                                window.remove_window();
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("compose-confirm-cancel")
                                            .label("Continue editing")
                                            .on_click(cx.listener(|app, _ev, _w, cx| {
                                                app.confirm_discard = false;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    ),
            );
        }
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
                    .child(self.identity_dropdown(cx)),
            );
        }
        root.into_any_element()
    }

    fn identity_dropdown(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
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
                    app.mark_dirty();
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
        menu = menu.child(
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
                    app.mark_dirty();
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
                        .child("Custom sender address"),
                ),
        );
        menu.into_any_element()
    }

    fn sync_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (field, state) in &self.inputs {
            let want = match field {
                FieldId::ComposeFrom => self.state.custom_from.clone(),
                FieldId::ComposeTo | FieldId::ComposeCc | FieldId::ComposeBcc => self
                    .recipient_drafts
                    .get(field)
                    .cloned()
                    .unwrap_or_default(),
                _ => self.state.subject.clone(),
            };
            if state.read(cx).value().as_ref() != want.as_str() {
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
