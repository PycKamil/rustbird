// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's Message Filters dialog
// (mailnews/search/content/FilterListDialog, FilterEditor) (MPL-2.0);
// see NOTICE.

//! Message Filters dialog: the rule list (enable, reorder, edit,
//! delete, run on the current folder, import Thunderbird
//! `msgFilterRules.dat`) and the rule editor. Rules are
//! `rustbird_core::filters::FilterRule`s in `<profile>/filters.json`,
//! the same file the CLI and sync use.

use super::*;
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use rustbird_core::filters::{
    import_thunderbird, load_filters, save_filters, FilterAction, FilterCondition, FilterField,
    FilterOp, FilterRule,
};
use std::rc::Rc;

/// Condition rows the editor shows (each has its own text inputs).
pub(crate) const MAX_CONDS: usize = 8;

/// The text inputs the filter editor owns (created with the others).
pub(crate) const FILTER_INPUTS: [FieldId; 2 + 2 * MAX_CONDS] = [
    FieldId::FilterName,
    FieldId::FilterFolder,
    FieldId::FilterValue(0),
    FieldId::FilterValue(1),
    FieldId::FilterValue(2),
    FieldId::FilterValue(3),
    FieldId::FilterValue(4),
    FieldId::FilterValue(5),
    FieldId::FilterValue(6),
    FieldId::FilterValue(7),
    FieldId::FilterHeader(0),
    FieldId::FilterHeader(1),
    FieldId::FilterHeader(2),
    FieldId::FilterHeader(3),
    FieldId::FilterHeader(4),
    FieldId::FilterHeader(5),
    FieldId::FilterHeader(6),
    FieldId::FilterHeader(7),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CondField {
    From,
    To,
    Cc,
    ToOrCc,
    Subject,
    Body,
    Header,
    Size,
    Attachment,
    Tag,
    All,
}

const COND_FIELDS: [(CondField, &str); 11] = [
    (CondField::From, "From"),
    (CondField::To, "To"),
    (CondField::Cc, "Cc"),
    (CondField::ToOrCc, "To or Cc"),
    (CondField::Subject, "Subject"),
    (CondField::Body, "Body"),
    (CondField::Header, "Header"),
    (CondField::Size, "Size (KB)"),
    (CondField::Attachment, "Attachments"),
    (CondField::Tag, "Tag"),
    (CondField::All, "All messages"),
];

impl CondField {
    fn label(self) -> &'static str {
        COND_FIELDS
            .iter()
            .find(|(f, _)| *f == self)
            .map(|(_, l)| *l)
            .unwrap_or("")
    }

    /// Operators offered for this field, with their labels.
    fn ops(self) -> &'static [(FilterOp, &'static str)] {
        const TEXT: &[(FilterOp, &str)] = &[
            (FilterOp::Contains, "contains"),
            (FilterOp::NotContains, "doesn't contain"),
            (FilterOp::Is, "is"),
            (FilterOp::IsNot, "isn't"),
            (FilterOp::BeginsWith, "begins with"),
            (FilterOp::EndsWith, "ends with"),
        ];
        const SIZE: &[(FilterOp, &str)] = &[
            (FilterOp::GreaterThan, "is greater than"),
            (FilterOp::LessThan, "is less than"),
        ];
        const ATT: &[(FilterOp, &str)] =
            &[(FilterOp::Is, "exist"), (FilterOp::IsNot, "don't exist")];
        const TAG: &[(FilterOp, &str)] =
            &[(FilterOp::Contains, "is"), (FilterOp::NotContains, "isn't")];
        match self {
            CondField::Size => SIZE,
            CondField::Attachment => ATT,
            CondField::Tag => TAG,
            CondField::All => &[],
            _ => TEXT,
        }
    }

    fn op_label(self, op: FilterOp) -> &'static str {
        self.ops()
            .iter()
            .find(|(o, _)| *o == op)
            .map(|(_, l)| *l)
            .unwrap_or("contains")
    }

    fn needs_value(self) -> bool {
        !matches!(self, CondField::Attachment | CondField::All)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CondRow {
    pub field: CondField,
    pub op: FilterOp,
}

impl Default for CondRow {
    fn default() -> Self {
        CondRow {
            field: CondField::From,
            op: FilterOp::Contains,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum ReadAction {
    #[default]
    Keep,
    Read,
    Unread,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum FileAction {
    #[default]
    Keep,
    Move,
    Junk,
    Trash,
}

/// Editable copy of one rule. Text lives in the arrays so the
/// fixed `FieldId` inputs can mirror it.
#[derive(Clone, Debug, Default)]
pub(crate) struct FilterForm {
    /// Index of the rule being edited; `None` = new rule.
    pub index: Option<usize>,
    pub name: String,
    pub enabled: bool,
    pub match_any: bool,
    pub accounts: Vec<String>,
    pub rows: Vec<CondRow>,
    pub values: [String; MAX_CONDS],
    pub headers: [String; MAX_CONDS],
    pub read: ReadAction,
    pub flag: bool,
    pub file: FileAction,
    pub folder: String,
    pub stop: bool,
    /// Tag keywords the rule adds.
    pub add_tags: Vec<String>,
    /// Tag definitions (names/colors) for the pickers and summaries,
    /// loaded when the dialog opens.
    pub tag_defs: TagSet,
    pub error: String,
}

impl FilterForm {
    pub fn new_rule() -> FilterForm {
        FilterForm {
            enabled: true,
            rows: vec![CondRow::default()],
            ..Default::default()
        }
    }

    /// Whether the editor can show `rule` without losing anything.
    pub fn can_edit(rule: &FilterRule) -> bool {
        rule.conditions.len() <= MAX_CONDS
    }

    pub fn from_rule(index: usize, rule: &FilterRule) -> FilterForm {
        let mut f = FilterForm {
            index: Some(index),
            name: rule.name.clone(),
            enabled: rule.enabled,
            match_any: rule.match_any,
            accounts: rule.accounts.clone(),
            ..Default::default()
        };
        for (i, c) in rule.conditions.iter().take(MAX_CONDS).enumerate() {
            let field = match &c.field {
                FilterField::From => CondField::From,
                FilterField::To => CondField::To,
                FilterField::Cc => CondField::Cc,
                FilterField::ToOrCc => CondField::ToOrCc,
                FilterField::Subject => CondField::Subject,
                FilterField::Body => CondField::Body,
                FilterField::Header(h) => {
                    f.headers[i] = h.clone();
                    CondField::Header
                }
                FilterField::Size => CondField::Size,
                FilterField::HasAttachment => CondField::Attachment,
                FilterField::Tag => CondField::Tag,
                FilterField::All => CondField::All,
            };
            f.values[i] = c.value.clone();
            // `is`/`is not` on a tag mean the same as contains/doesn't
            // (membership); the editor offers only the latter pair.
            let op = match (field, c.op) {
                (CondField::Tag, FilterOp::Is) => FilterOp::Contains,
                (CondField::Tag, FilterOp::IsNot) => FilterOp::NotContains,
                (_, op) => op,
            };
            f.rows.push(CondRow { field, op });
        }
        if f.rows.is_empty() {
            f.rows.push(CondRow::default());
        }
        // Mirrors evaluation: the last read/unread wins, the first
        // filing action wins.
        for a in &rule.actions {
            match a {
                FilterAction::MarkRead => f.read = ReadAction::Read,
                FilterAction::MarkUnread => f.read = ReadAction::Unread,
                FilterAction::MarkFlagged => f.flag = true,
                FilterAction::AddTag(t) => {
                    if !f.add_tags.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                        f.add_tags.push(t.clone());
                    }
                }
                FilterAction::Stop => f.stop = true,
                FilterAction::MoveTo(d) if f.file == FileAction::Keep => {
                    f.file = FileAction::Move;
                    f.folder = d.clone();
                }
                FilterAction::MarkJunk if f.file == FileAction::Keep => f.file = FileAction::Junk,
                FilterAction::Delete if f.file == FileAction::Keep => f.file = FileAction::Trash,
                _ => {}
            }
        }
        f
    }

    pub fn to_rule(&self) -> Result<FilterRule, String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("Give the filter a name.".into());
        }
        let mut conditions = Vec::new();
        for (i, r) in self.rows.iter().enumerate() {
            let value = self.values[i].trim().to_string();
            let field = match r.field {
                CondField::From => FilterField::From,
                CondField::To => FilterField::To,
                CondField::Cc => FilterField::Cc,
                CondField::ToOrCc => FilterField::ToOrCc,
                CondField::Subject => FilterField::Subject,
                CondField::Body => FilterField::Body,
                CondField::Header => {
                    let h = self.headers[i].trim().trim_end_matches(':').trim();
                    if h.is_empty() {
                        return Err(format!("Condition {}: enter a header name.", i + 1));
                    }
                    FilterField::Header(h.to_string())
                }
                CondField::Size => FilterField::Size,
                CondField::Attachment => FilterField::HasAttachment,
                CondField::Tag => FilterField::Tag,
                CondField::All => FilterField::All,
            };
            if r.field == CondField::Tag && !rustbird_core::tags::is_valid_keyword(&value) {
                return Err(format!("Condition {}: choose a tag.", i + 1));
            }
            if r.field.needs_value() && value.is_empty() {
                return Err(format!("Condition {}: enter a value.", i + 1));
            }
            if r.field == CondField::Size && value.parse::<u64>().is_err() {
                return Err(format!(
                    "Condition {}: size is a whole number of KB.",
                    i + 1
                ));
            }
            // Keep the operator valid for the field.
            let op = if r.field.ops().iter().any(|(o, _)| *o == r.op) || r.field == CondField::All {
                r.op
            } else {
                r.field.ops()[0].0
            };
            conditions.push(FilterCondition {
                field,
                op,
                value: if r.field.needs_value() {
                    value
                } else {
                    String::new()
                },
            });
        }
        if conditions.is_empty() {
            return Err("Add at least one condition.".into());
        }
        let mut actions = Vec::new();
        match self.read {
            ReadAction::Keep => {}
            ReadAction::Read => actions.push(FilterAction::MarkRead),
            ReadAction::Unread => actions.push(FilterAction::MarkUnread),
        }
        if self.flag {
            actions.push(FilterAction::MarkFlagged);
        }
        for t in &self.add_tags {
            actions.push(FilterAction::AddTag(t.clone()));
        }
        match self.file {
            FileAction::Keep => {}
            FileAction::Move => {
                let d = self.folder.trim().trim_matches('/');
                if d.is_empty() {
                    return Err("Choose the folder to move messages to.".into());
                }
                actions.push(FilterAction::MoveTo(d.to_string()));
            }
            FileAction::Junk => actions.push(FilterAction::MarkJunk),
            FileAction::Trash => actions.push(FilterAction::Delete),
        }
        if actions.is_empty() {
            return Err("Choose at least one action.".into());
        }
        if self.stop {
            actions.push(FilterAction::Stop);
        }
        Ok(FilterRule {
            name: name.to_string(),
            enabled: self.enabled,
            accounts: self.accounts.clone(),
            match_any: self.match_any,
            conditions,
            actions,
        })
    }

    fn remove_row(&mut self, i: usize) {
        if i >= self.rows.len() || self.rows.len() == 1 {
            return;
        }
        self.rows.remove(i);
        for j in i..MAX_CONDS - 1 {
            self.values[j] = std::mem::take(&mut self.values[j + 1]);
            self.headers[j] = std::mem::take(&mut self.headers[j + 1]);
        }
        self.values[MAX_CONDS - 1].clear();
        self.headers[MAX_CONDS - 1].clear();
    }

    fn set_field(&mut self, i: usize, field: CondField) {
        let Some(r) = self.rows.get_mut(i) else {
            return;
        };
        if r.field == field {
            return;
        }
        r.field = field;
        if !field.ops().iter().any(|(o, _)| *o == r.op) {
            r.op = field.ops().first().map(|(o, _)| *o).unwrap_or(FilterOp::Is);
        }
        if field == CondField::Size && self.values[i].trim().parse::<u64>().is_err() {
            self.values[i].clear();
        }
        if field == CondField::Tag && self.tag_defs.get(self.values[i].trim()).is_none() {
            self.values[i] = self
                .tag_defs
                .tags
                .first()
                .map(|t| t.key.clone())
                .unwrap_or_default();
        }
    }

    fn toggle_add_tag(&mut self, key: &str) {
        if let Some(pos) = self
            .add_tags
            .iter()
            .position(|t| t.eq_ignore_ascii_case(key))
        {
            self.add_tags.remove(pos);
        } else {
            self.add_tags.push(key.to_string());
        }
    }
}

/// One-line human summary of a rule for the list.
pub(crate) fn rule_summary(r: &FilterRule, defs: &TagSet) -> String {
    let conds: Vec<String> = r
        .conditions
        .iter()
        .map(|c| {
            let f = FilterForm::from_rule(
                0,
                &FilterRule {
                    conditions: vec![c.clone()],
                    ..r.clone()
                },
            );
            let row = f.rows[0];
            match row.field {
                CondField::All => "all messages".to_string(),
                CondField::Attachment => format!("attachments {}", row.field.op_label(c.op)),
                CondField::Header => {
                    format!(
                        "{} {} \"{}\"",
                        f.headers[0],
                        row.field.op_label(c.op),
                        c.value
                    )
                }
                CondField::Size => format!("size {} {} KB", row.field.op_label(c.op), c.value),
                CondField::Tag => format!(
                    "tag {} \"{}\"",
                    row.field.op_label(row.op),
                    defs.display_name(&c.value)
                ),
                fld => format!(
                    "{} {} \"{}\"",
                    fld.label().to_lowercase(),
                    fld.op_label(c.op),
                    c.value
                ),
            }
        })
        .collect();
    let acts: Vec<String> = r
        .actions
        .iter()
        .map(|a| match a {
            FilterAction::MoveTo(d) => format!("move to {}", d),
            FilterAction::MarkRead => "mark read".into(),
            FilterAction::MarkUnread => "mark unread".into(),
            FilterAction::MarkFlagged => "star".into(),
            FilterAction::AddTag(t) => format!("tag \"{}\"", defs.display_name(t)),
            FilterAction::MarkJunk => "move to Junk".into(),
            FilterAction::Delete => "move to Trash".into(),
            FilterAction::Stop => "stop".into(),
        })
        .collect();
    format!(
        "If {} → {}",
        conds.join(if r.match_any { " or " } else { " and " }),
        acts.join(", ")
    )
}

impl RustbirdApp {
    pub(crate) fn filter_field_text(&self, f: FieldId) -> &str {
        let ff = &self.filter_form;
        match f {
            FieldId::FilterName => &ff.name,
            FieldId::FilterFolder => &ff.folder,
            FieldId::FilterValue(i) => ff.values.get(i as usize).map(|s| s.as_str()).unwrap_or(""),
            FieldId::FilterHeader(i) => {
                ff.headers.get(i as usize).map(|s| s.as_str()).unwrap_or("")
            }
            _ => "",
        }
    }

    pub(crate) fn filter_field_text_mut(&mut self, f: FieldId) -> &mut String {
        let ff = &mut self.filter_form;
        match f {
            FieldId::FilterName => &mut ff.name,
            FieldId::FilterValue(i) => &mut ff.values[(i as usize).min(MAX_CONDS - 1)],
            FieldId::FilterHeader(i) => &mut ff.headers[(i as usize).min(MAX_CONDS - 1)],
            _ => &mut ff.folder,
        }
    }

    pub(crate) fn open_filters(&mut self) {
        self.filters = load_filters(&self.profile_dir);
        self.filter_form.tag_defs = TagSet::load(&self.profile_dir);
        self.filter_editing = false;
        self.filter_notice.clear();
        self.show_filters = true;
        self.blur_fields();
    }

    fn save_filter_list(&mut self) -> bool {
        match save_filters(&self.profile_dir, &self.filters) {
            Ok(()) => true,
            Err(e) => {
                self.filter_notice = format!("Could not save filters: {}", e);
                false
            }
        }
    }

    fn edit_filter(&mut self, index: Option<usize>) {
        let tag_defs = std::mem::take(&mut self.filter_form.tag_defs);
        self.filter_form = match index.and_then(|i| self.filters.get(i).map(|r| (i, r))) {
            Some((i, r)) => FilterForm::from_rule(i, r),
            None => FilterForm::new_rule(),
        };
        self.filter_form.tag_defs = tag_defs;
        self.filter_editing = true;
        self.overlay_scroll
            .set_offset(gpui::point(px(0.0), px(0.0)));
        self.focus_request = Some(FieldId::FilterName);
    }

    fn save_filter_form(&mut self) {
        let rule = match self.filter_form.to_rule() {
            Ok(r) => r,
            Err(e) => {
                self.filter_form.error = e;
                return;
            }
        };
        let index = self.filter_form.index;
        if self
            .filters
            .iter()
            .enumerate()
            .any(|(i, r)| r.name == rule.name && Some(i) != index)
        {
            self.filter_form.error = format!("A filter named \"{}\" already exists.", rule.name);
            return;
        }
        let name = rule.name.clone();
        match index {
            Some(i) if i < self.filters.len() => self.filters[i] = rule,
            _ => self.filters.push(rule),
        }
        if self.save_filter_list() {
            self.filter_editing = false;
            self.filter_notice.clear();
            self.blur_fields();
            self.set_status(format!("Saved filter {}", name));
        } else {
            self.filter_form.error = self.filter_notice.clone();
        }
    }

    fn import_tb_filters(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("Import Thunderbird filters (msgFilterRules.dat)")
            .add_filter("Thunderbird filters", &["dat"])
            .pick_file()
        else {
            return;
        };
        let text = match std::fs::read(&path) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) => {
                self.filter_notice = format!("Could not read {}: {}", path.display(), e);
                return;
            }
        };
        // One account: scope to it; several: leave unscoped (the file
        // does not say which Rustbird account it belonged to).
        let account =
            (self.profile.accounts.len() == 1).then(|| self.profile.accounts[0].id.clone());
        let imp = import_thunderbird(&text, account.as_deref());
        let n = imp.rules.len();
        for r in imp.rules {
            match self.filters.iter_mut().find(|x| x.name == r.name) {
                Some(slot) => *slot = r,
                None => self.filters.push(r),
            }
        }
        if self.save_filter_list() {
            self.filter_notice = if imp.warnings.is_empty() {
                format!("Imported {} filter(s).", n)
            } else {
                format!(
                    "Imported {} filter(s). Skipped:\n• {}",
                    n,
                    imp.warnings.join("\n• ")
                )
            };
        }
    }

    /// Run enabled filters over the selected folder on a background
    /// thread (Thunderbird "Run Filters on Folder"). With exactly one
    /// account its scoped rules run too; otherwise only unscoped rules
    /// (local folders are shared by every account).
    pub(crate) fn run_filters_on_folder(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            self.set_status("Busy — try again when the current task finishes");
            return;
        }
        let rules = load_filters(&self.profile_dir);
        let account =
            (self.profile.accounts.len() == 1).then(|| self.profile.accounts[0].id.clone());
        if !rules
            .iter()
            .any(|r| r.enabled && r.applies_to(account.as_deref()))
        {
            self.set_status(
                "No enabled filters apply here — add one in Settings → Message Filters",
            );
            return;
        }
        let folder = self.selected_folder.clone();
        let store = self.store.clone();
        let (tx, rx) = channel::<PendingResult>();
        thread::spawn(move || {
            let text = match store.run_filters_on_folder(&rules, account.as_deref(), &folder, false)
            {
                Ok(hits) => {
                    let moved = hits
                        .iter()
                        .filter(|(_, _, _, d)| !d.eq_ignore_ascii_case(&folder))
                        .count();
                    format!("OK: Filters: {} matched, {} moved", hits.len(), moved)
                }
                Err(e) => format!("ERR: filters on {}: {}", folder, e),
            };
            let _ = tx.send(PendingResult {
                text,
                new_mail: Vec::new(),
                notify: false,
            });
        });
        self.pending = Some(rx);
        self.pending_label = "Running filters…".to_string();
        // Moves/flags the filters make go up to the server right after.
        self.push_after_pending = true;
        self.set_status(format!("Running filters on {}…", self.selected_folder));
        self.start_poll(cx);
    }

    /// Kit button opening a menu of `options`; picking one calls `set`.
    fn menu_picker<T: Copy + PartialEq + 'static>(
        &self,
        id: SharedString,
        options: &[(T, &'static str)],
        current: T,
        cx: &mut Context<Self>,
        set: impl Fn(&mut RustbirdApp, T) + 'static,
    ) -> gpui::AnyElement {
        let label = options
            .iter()
            .find(|(v, _)| *v == current)
            .map(|(_, l)| *l)
            .unwrap_or("");
        let options: Vec<(T, &'static str)> = options.to_vec();
        let entity = cx.weak_entity();
        let set = Rc::new(set);
        Button::new(id)
            .label(label.to_string())
            .small()
            .outline()
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _window, _cx| {
                for (v, l) in options.iter().copied() {
                    let entity = entity.clone();
                    let set = set.clone();
                    menu = menu.item(PopupMenuItem::new(l).checked(v == current).on_click(
                        move |_ev, _window, cx| {
                            let _ = entity.update(cx, |app, cx| {
                                set(app, v);
                                cx.notify();
                            });
                        },
                    ));
                }
                menu
            })
            .into_any_element()
    }

    /// Dropdown of the defined tags for condition row `row`; shows a
    /// keyword with no definition by its keyword.
    fn tag_picker(&self, row: usize, current: &str, cx: &mut Context<Self>) -> gpui::AnyElement {
        let defs = &self.filter_form.tag_defs;
        let label = if current.is_empty() {
            "Choose a tag".to_string()
        } else {
            defs.display_name(current).to_string()
        };
        let options: Vec<(String, String)> = defs
            .tags
            .iter()
            .map(|t| (t.key.clone(), t.name.clone()))
            .collect();
        let current = current.to_string();
        let entity = cx.weak_entity();
        Button::new(SharedString::from(format!("flt-tagval-{}", row)))
            .label(label)
            .small()
            .outline()
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _window, _cx| {
                for (key, name) in options.iter().cloned() {
                    let entity = entity.clone();
                    let checked = key.eq_ignore_ascii_case(&current);
                    menu = menu.item(PopupMenuItem::new(name).checked(checked).on_click(
                        move |_ev, _window, cx| {
                            let key = key.clone();
                            let _ = entity.update(cx, |app, cx| {
                                if let Some(v) = app.filter_form.values.get_mut(row) {
                                    *v = key;
                                }
                                cx.notify();
                            });
                        },
                    ));
                }
                menu
            })
            .into_any_element()
    }

    pub(crate) fn filters_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let body = if self.filter_editing {
            self.filter_editor(cx)
        } else {
            self.filter_list(cx)
        };
        let title = match (self.filter_editing, self.filter_form.index) {
            (false, _) => "Message Filters",
            (true, None) => "New Filter",
            (true, Some(_)) => "Edit Filter",
        };
        self.overlay_shell(title, 760.0, 640.0, cx, body)
    }

    fn filter_list(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let mut body = div().flex().flex_col().gap_2().p_5();
        body = body.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div().flex_1().min_w_0().text_xs().text_color(p.muted).child(
                        "Filters run top to bottom on new Inbox mail when you get messages, \
                         before junk filtering. The first filter that moves a message ends the run.",
                    ),
                )
                .child(Self::action_button(
                    "flt-new",
                    KitIcon::Plus,
                    "New Filter",
                    BtnStyle::Primary,
                    true,
                    cx,
                    |app, _cx| app.edit_filter(None),
                )),
        );
        if !self.filter_notice.is_empty() {
            body = body.child(
                div()
                    .rounded_lg()
                    .px(px(12.0))
                    .py(px(8.0))
                    .bg(p.hover)
                    .text_xs()
                    .text_color(p.fg)
                    .child(self.filter_notice.clone()),
            );
        }
        if self.filters.is_empty() {
            body = body.child(
                div()
                    .py(px(24.0))
                    .text_sm()
                    .text_color(p.muted)
                    .text_center()
                    .child("No filters yet. Create one to sort mail automatically."),
            );
        }
        let n = self.filters.len();
        for (i, r) in self.filters.iter().enumerate() {
            let scope = if r.accounts.is_empty() {
                String::new()
            } else {
                {
                    let names: Vec<String> = r
                        .accounts
                        .iter()
                        .map(|id| {
                            self.profile
                                .accounts
                                .iter()
                                .find(|a| &a.id == id)
                                .map(|a| a.email.clone())
                                .unwrap_or_else(|| id.clone())
                        })
                        .collect();
                    format!("Only {}", names.join(", "))
                }
            };
            let editable = FilterForm::can_edit(r);
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded_lg()
                    .border_1()
                    .border_color(p.border)
                    .child(
                        Switch::new(SharedString::from(format!("flt-on-{}", i)))
                            .checked(r.enabled)
                            .on_change(cx.listener(move |app, _checked, _w, cx| {
                                if let Some(r) = app.filters.get_mut(i) {
                                    r.enabled = !r.enabled;
                                }
                                app.save_filter_list();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if r.enabled { p.fg } else { p.muted })
                                            .child(r.name.clone()),
                                    )
                                    .when(!scope.is_empty(), |d| {
                                        d.child(div().text_xs().text_color(p.muted).child(scope))
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(rule_summary(r, &self.filter_form.tag_defs)),
                            ),
                    )
                    .child(self.icon_button(
                        SharedString::from(format!("flt-up-{}", i)),
                        KitIcon::ArrowUp,
                        "Move up",
                        i > 0,
                        cx,
                        move |app, _cx| {
                            if i > 0 && i < app.filters.len() {
                                app.filters.swap(i, i - 1);
                                app.save_filter_list();
                            }
                        },
                    ))
                    .child(self.icon_button(
                        SharedString::from(format!("flt-down-{}", i)),
                        KitIcon::ArrowDown,
                        "Move down",
                        i + 1 < n,
                        cx,
                        move |app, _cx| {
                            if i + 1 < app.filters.len() {
                                app.filters.swap(i, i + 1);
                                app.save_filter_list();
                            }
                        },
                    ))
                    .child(self.icon_button(
                        SharedString::from(format!("flt-edit-{}", i)),
                        KitIcon::SquarePen,
                        if editable {
                            "Edit"
                        } else {
                            "Too many conditions for the editor — use `rustbird filter`"
                        },
                        editable,
                        cx,
                        move |app, _cx| app.edit_filter(Some(i)),
                    ))
                    .child(self.icon_button(
                        SharedString::from(format!("flt-del-{}", i)),
                        KitIcon::Trash,
                        "Delete",
                        true,
                        cx,
                        move |app, _cx| {
                            if i < app.filters.len() {
                                let r = app.filters.remove(i);
                                if app.save_filter_list() {
                                    app.set_status(format!("Deleted filter {}", r.name));
                                }
                            }
                        },
                    )),
            );
        }
        let folder = self.selected_folder.clone();
        body = body.child(div().h(px(1.0)).bg(p.border).my(px(6.0))).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(Self::action_button(
                    "flt-run",
                    KitIcon::Play,
                    &format!("Run Now on {}", folder),
                    BtnStyle::Normal,
                    self.filters.iter().any(|r| r.enabled) && self.pending.is_none(),
                    cx,
                    |app, cx| {
                        app.show_filters = false;
                        app.run_filters_on_folder(cx);
                    },
                ))
                .child(div().flex_1())
                .child(self.button(
                    "flt-import",
                    "Import from Thunderbird…",
                    BtnStyle::Quiet,
                    true,
                    cx,
                    |app, _cx| app.import_tb_filters(),
                )),
        );
        body.into_any_element()
    }

    fn filter_section(p: &Palette, title: &str) -> gpui::AnyElement {
        div()
            .pt(px(8.0))
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.fg)
            .child(title.to_string())
            .into_any_element()
    }

    fn filter_editor(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let f = &self.filter_form;
        let mut body = div().flex().flex_col().gap_2().p_5();
        body = body
            .child(self.field_row("Filter name", FieldId::FilterName, "flt-name", cx))
            .child(self.toggle_row(
                "flt-enabled",
                "Enabled",
                "Run this filter on new mail.",
                f.enabled,
                cx,
                |app, _cx| app.filter_form.enabled = !app.filter_form.enabled,
            ));

        // Account scope.
        let mut scope = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(
                div()
                    .w(px(120.0))
                    .text_sm()
                    .text_color(p.muted)
                    .child("Apply to"),
            )
            .child(self.chip(
                "flt-acct-all",
                "All accounts",
                f.accounts.is_empty(),
                cx,
                |app, _cx| app.filter_form.accounts.clear(),
            ));
        let mut ids: Vec<(String, String)> = self
            .profile
            .accounts
            .iter()
            .map(|a| (a.id.clone(), a.email.clone()))
            .collect();
        for a in &f.accounts {
            if !ids.iter().any(|(id, _)| id == a) {
                ids.push((a.clone(), format!("{} (removed)", a)));
            }
        }
        for (id, label) in ids {
            let on = f.accounts.contains(&id);
            scope = scope.child(self.chip(
                SharedString::from(format!("flt-acct-{}", id)),
                &label,
                on,
                cx,
                move |app, _cx| {
                    let acc = &mut app.filter_form.accounts;
                    if let Some(pos) = acc.iter().position(|x| *x == id) {
                        acc.remove(pos);
                    } else {
                        acc.push(id.clone());
                    }
                },
            ));
        }
        body = body.child(scope);

        // Conditions.
        body = body
            .child(Self::filter_section(&p, "When a message matches"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_1()
                    .child(
                        self.chip("flt-all", "All conditions", !f.match_any, cx, |app, _cx| {
                            app.filter_form.match_any = false
                        }),
                    )
                    .child(
                        self.chip("flt-any", "Any condition", f.match_any, cx, |app, _cx| {
                            app.filter_form.match_any = true
                        }),
                    ),
            );
        for (i, row) in f.rows.iter().enumerate() {
            let mut line = div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(self.menu_picker(
                    SharedString::from(format!("flt-field-{}", i)),
                    &COND_FIELDS,
                    row.field,
                    cx,
                    move |app, v| app.filter_form.set_field(i, v),
                ));
            if row.field == CondField::Header {
                line = line.child(div().w(px(130.0)).child(self.text_input(
                    FieldId::FilterHeader(i as u8),
                    HEADER_IDS[i],
                    false,
                    cx,
                )));
            }
            if !row.field.ops().is_empty() {
                line = line.child(self.menu_picker(
                    SharedString::from(format!("flt-op-{}", i)),
                    row.field.ops(),
                    row.op,
                    cx,
                    move |app, v| {
                        if let Some(r) = app.filter_form.rows.get_mut(i) {
                            r.op = v;
                        }
                    },
                ));
            }
            line = if row.field == CondField::Tag {
                line.child(self.tag_picker(i, f.values[i].trim(), cx))
                    .child(div().flex_1())
            } else if row.field.needs_value() {
                line.child(div().flex_1().min_w_0().child(self.text_input(
                    FieldId::FilterValue(i as u8),
                    VALUE_IDS[i],
                    false,
                    cx,
                )))
            } else {
                line.child(div().flex_1())
            };
            line = line.child(self.icon_button(
                SharedString::from(format!("flt-rm-{}", i)),
                KitIcon::X,
                "Remove condition",
                f.rows.len() > 1,
                cx,
                move |app, _cx| app.filter_form.remove_row(i),
            ));
            body = body.child(line);
        }
        if f.rows.len() < MAX_CONDS {
            body = body.child(div().flex().flex_row().child(Self::action_button(
                "flt-add-cond",
                KitIcon::Plus,
                "Add condition",
                BtnStyle::Quiet,
                true,
                cx,
                |app, _cx| {
                    if app.filter_form.rows.len() < MAX_CONDS {
                        app.filter_form.rows.push(CondRow::default());
                    }
                },
            )));
        }

        // Actions.
        let read_opts = [
            (ReadAction::Keep, "Leave as is"),
            (ReadAction::Read, "Mark as read"),
            (ReadAction::Unread, "Mark as unread"),
        ];
        let file_opts = [
            (FileAction::Keep, "Keep in folder"),
            (FileAction::Move, "Move to folder"),
            (FileAction::Junk, "Move to Junk"),
            (FileAction::Trash, "Move to Trash"),
        ];
        let label_cell = |s: &str| {
            div()
                .w(px(120.0))
                .text_sm()
                .text_color(p.muted)
                .child(s.to_string())
        };
        body = body
            .child(Self::filter_section(&p, "Do this"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(label_cell("Read status"))
                    .child(self.menu_picker(
                        "flt-read".into(),
                        &read_opts,
                        f.read,
                        cx,
                        |app, v| app.filter_form.read = v,
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(label_cell("File"))
                    .child(
                        self.menu_picker("flt-file".into(), &file_opts, f.file, cx, |app, v| {
                            app.filter_form.file = v
                        }),
                    )
                    .when(f.file == FileAction::Move, |d| {
                        d.child(div().flex_1().min_w_0().child(self.text_input(
                            FieldId::FilterFolder,
                            "flt-folder",
                            false,
                            cx,
                        )))
                    }),
            );
        if f.file == FileAction::Move {
            // Existing folders matching what was typed, as shortcuts.
            let typed = f.folder.trim().to_lowercase();
            let mut sugg = div().flex().flex_row().flex_wrap().gap_1().pl(px(128.0));
            let mut shown = 0;
            for fi in &self.folders {
                if shown >= 10 {
                    break;
                }
                let name = fi.name.clone();
                if name.eq_ignore_ascii_case(&f.folder) || !name.to_lowercase().contains(&typed) {
                    continue;
                }
                shown += 1;
                let label = name.clone();
                sugg = sugg.child(self.chip(
                    SharedString::from(format!("flt-sugg-{}", name)),
                    &label,
                    false,
                    cx,
                    move |app, _cx| app.filter_form.folder = name.clone(),
                ));
            }
            if shown > 0 {
                body = body.child(sugg);
            }
            let exists = self
                .folders
                .iter()
                .any(|fi| fi.name.eq_ignore_ascii_case(f.folder.trim()));
            if !f.folder.trim().is_empty() && !exists {
                body = body.child(div().pl(px(128.0)).text_xs().text_color(p.muted).child(
                    "New folder — it will be created when the filter first moves a message.",
                ));
            }
        }
        let mut tag_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(label_cell("Add tags"));
        let mut tag_keys: Vec<String> = f.tag_defs.tags.iter().map(|t| t.key.clone()).collect();
        for t in &f.add_tags {
            if !tag_keys.iter().any(|k| k.eq_ignore_ascii_case(t)) {
                tag_keys.push(t.clone());
            }
        }
        for key in tag_keys {
            let on = f.add_tags.iter().any(|t| t.eq_ignore_ascii_case(&key));
            let label = f.tag_defs.display_name(&key).to_string();
            tag_row = tag_row.child(self.chip(
                SharedString::from(format!("flt-tag-{}", key)),
                &label,
                on,
                cx,
                move |app, _cx| app.filter_form.toggle_add_tag(&key),
            ));
        }
        body = body
            .child(tag_row)
            .child(self.toggle_row(
                "flt-flag",
                "Star the message",
                "",
                f.flag,
                cx,
                |app, _cx| app.filter_form.flag = !app.filter_form.flag,
            ))
            .child(self.toggle_row(
                "flt-stop",
                "Stop running later filters",
                "Filters below this one are skipped for matching messages.",
                f.stop,
                cx,
                |app, _cx| app.filter_form.stop = !app.filter_form.stop,
            ));
        if !f.error.is_empty() {
            body = body.child(div().text_sm().text_color(p.danger).child(f.error.clone()));
        }
        body = body.child(div().h(px(1.0)).bg(p.border).my(px(6.0))).child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .child(div().flex_1())
                .child(self.button(
                    "flt-cancel",
                    "Cancel",
                    BtnStyle::Normal,
                    true,
                    cx,
                    |app, _cx| {
                        app.filter_editing = false;
                        app.blur_fields();
                    },
                ))
                .child(self.button(
                    "flt-save",
                    "Save Filter",
                    BtnStyle::Primary,
                    true,
                    cx,
                    |app, _cx| app.save_filter_form(),
                )),
        );
        body.into_any_element()
    }
}

const VALUE_IDS: [&str; MAX_CONDS] = [
    "flt-val-0",
    "flt-val-1",
    "flt-val-2",
    "flt-val-3",
    "flt-val-4",
    "flt-val-5",
    "flt-val-6",
    "flt-val-7",
];
const HEADER_IDS: [&str; MAX_CONDS] = [
    "flt-hdr-0",
    "flt-hdr-1",
    "flt-hdr-2",
    "flt-hdr-3",
    "flt-hdr-4",
    "flt-hdr-5",
    "flt-hdr-6",
    "flt-hdr-7",
];

#[cfg(test)]
mod tests {
    use super::*;
    use rustbird_core::filters::{parse_action, parse_condition};

    fn rule(conds: &[&str], acts: &[&str]) -> FilterRule {
        FilterRule {
            name: "r".into(),
            enabled: true,
            accounts: vec!["a".into()],
            match_any: true,
            conditions: conds.iter().map(|c| parse_condition(c).unwrap()).collect(),
            actions: acts.iter().map(|a| parse_action(a).unwrap()).collect(),
        }
    }

    #[test]
    fn tag_rows_normalise_and_summarise() {
        let r = rule(&["tag is $label2"], &["tag $label1"]);
        let mut f = FilterForm::from_rule(0, &r);
        assert_eq!(f.rows[0].op, FilterOp::Contains);
        assert_eq!(
            rule_summary(&r, &TagSet::default()),
            "If tag is \"Work\" → tag \"Important\""
        );
        f.toggle_add_tag("$LABEL1");
        assert!(f.add_tags.is_empty());
        f.values[0].clear();
        assert!(f.to_rule().unwrap_err().contains("tag"));
        f.tag_defs = TagSet::default();
        f.set_field(0, CondField::Subject);
        f.set_field(0, CondField::Tag);
        assert_eq!(f.values[0], "$label1");
    }

    #[test]
    fn form_round_trips_rules() {
        for r in [
            rule(
                &[
                    "from contains x",
                    "header:List-Id is <l>",
                    "size gt 10",
                    "attachment is-not",
                ],
                &["mark-read", "flag", "move-to A/B", "stop"],
            ),
            rule(&["all"], &["junk"]),
            rule(&["subject not-contains y"], &["mark-unread", "delete"]),
            rule(
                &["tag contains $label1", "tag not-contains todo"],
                &["flag", "tag $label4", "tag todo"],
            ),
        ] {
            let f = FilterForm::from_rule(3, &r);
            assert_eq!(f.index, Some(3));
            assert_eq!(f.to_rule().unwrap(), r);
        }
    }

    #[test]
    fn form_normalises_like_evaluation() {
        let r = rule(
            &["all"],
            &["mark-read", "move-to X", "mark-unread", "move-to Y", "junk"],
        );
        let f = FilterForm::from_rule(0, &r);
        assert_eq!(f.read, ReadAction::Unread);
        assert_eq!((f.file, f.folder.as_str()), (FileAction::Move, "X"));
    }

    #[test]
    fn form_validation() {
        let mut f = FilterForm::new_rule();
        assert!(f.to_rule().unwrap_err().contains("name"));
        f.name = "n".into();
        assert!(f.to_rule().unwrap_err().contains("value"));
        f.values[0] = "bob".into();
        assert!(f.to_rule().unwrap_err().contains("action"));
        f.file = FileAction::Move;
        assert!(f.to_rule().unwrap_err().contains("folder"));
        f.folder = "/Lists/".into();
        let r = f.to_rule().unwrap();
        assert_eq!(r.actions, vec![FilterAction::MoveTo("Lists".into())]);
        f.set_field(0, CondField::Size);
        assert_eq!(f.rows[0].op, FilterOp::GreaterThan);
        assert!(f.values[0].is_empty());
        f.values[0] = "big".into();
        assert!(f.to_rule().is_err());
        f.set_field(0, CondField::Header);
        f.values[0] = "v".into();
        assert!(f.to_rule().unwrap_err().contains("header"));
    }

    #[test]
    fn remove_row_shifts_text() {
        let mut f = FilterForm::new_rule();
        f.rows = vec![CondRow::default(); 3];
        f.values[0] = "a".into();
        f.values[1] = "b".into();
        f.values[2] = "c".into();
        f.remove_row(1);
        assert_eq!(f.rows.len(), 2);
        assert_eq!(
            (
                f.values[0].as_str(),
                f.values[1].as_str(),
                f.values[2].as_str()
            ),
            ("a", "c", "")
        );
        f.remove_row(0);
        f.remove_row(0); // last row stays
        assert_eq!(f.rows.len(), 1);
    }

    #[test]
    fn summary_reads_naturally() {
        let r = rule(
            &["from contains bob", "size gt 5"],
            &["mark-read", "move-to L"],
        );
        assert_eq!(
            rule_summary(&r, &TagSet::default()),
            "If from contains \"bob\" or size is greater than 5 KB → mark read, move to L"
        );
    }
}
