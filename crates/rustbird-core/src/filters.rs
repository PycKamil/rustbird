// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's mailnews/search
// (nsMsgFilter, nsMsgFilterList, msgFilterRules.dat) (MPL-2.0); see NOTICE.

//! Message filters (rules): ordered "if conditions then actions" rules
//! applied to new Inbox mail at sync and on demand to any folder.
//! Thunderbird equivalent: `mailnews/search` filters (`nsMsgFilter`,
//! `nsMsgFilterList`) and the per-account `msgFilterRules.dat`.
//!
//! Rules live in `<profile>/filters.json` (one list for the profile;
//! a rule may be scoped to accounts). This module is pure: it decides
//! what a message should get ([`FilterPlan`]); the store executes it.
//!
//! Semantics: enabled rules are evaluated in order. Flag actions
//! accumulate across matching rules; the first matching rule with a
//! filing action (move / junk / delete) decides the destination and
//! ends evaluation, as does an explicit `stop`.

use crate::{contains_ci, Flags, MailAddress, Message};
use serde::{Deserialize, Serialize};
use std::path::Path;

const FILE: &str = "filters.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterField {
    From,
    To,
    Cc,
    ToOrCc,
    Subject,
    Body,
    /// Any header by name, e.g. `List-Id`.
    Header(String),
    /// Message size in KB (Thunderbird semantics).
    Size,
    /// `is` / `is_not` only; value ignored.
    HasAttachment,
    /// Matches every message (Thunderbird "Match all messages").
    All,
    /// Tag keyword membership: `contains`/`is` test for the tag,
    /// `not_contains`/`is_not` for its absence. Value is a keyword.
    Tag,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterOp {
    Contains,
    NotContains,
    Is,
    IsNot,
    BeginsWith,
    EndsWith,
    GreaterThan,
    LessThan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterCondition {
    pub field: FilterField,
    pub op: FilterOp,
    #[serde(default)]
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterAction {
    MoveTo(String),
    MarkRead,
    MarkUnread,
    MarkFlagged,
    /// File into Junk (does not train the junk filter).
    MarkJunk,
    /// Thunderbird delete: move to Trash.
    Delete,
    /// Add a tag (keyword).
    AddTag(String),
    /// Stop evaluating later rules.
    Stop,
}

impl FilterAction {
    fn files(&self) -> bool {
        matches!(
            self,
            FilterAction::MoveTo(_) | FilterAction::MarkJunk | FilterAction::Delete
        )
    }
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterRule {
    pub name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Account ids this rule applies to; empty = every account.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<String>,
    /// true = any condition (OR); false = all conditions (AND).
    #[serde(default)]
    pub match_any: bool,
    pub conditions: Vec<FilterCondition>,
    pub actions: Vec<FilterAction>,
}

impl FilterRule {
    /// Whether this rule is in scope for `account`. `None` (a manual
    /// run not tied to an account) only runs unscoped rules: local
    /// folders are shared by all accounts, so an account-scoped rule
    /// must never fire on mail that may belong to another account.
    pub fn applies_to(&self, account: Option<&str>) -> bool {
        match account {
            None => self.accounts.is_empty(),
            Some(a) => self.accounts.is_empty() || self.accounts.iter().any(|x| x == a),
        }
    }

    pub fn matches(&self, m: &Message) -> bool {
        if self.conditions.is_empty() {
            return false;
        }
        if self.match_any {
            self.conditions.iter().any(|c| c.matches(m))
        } else {
            self.conditions.iter().all(|c| c.matches(m))
        }
    }
}

fn addr_strings(addrs: &[MailAddress]) -> Vec<String> {
    let mut v = Vec::with_capacity(addrs.len() * 2);
    for a in addrs {
        v.push(a.email.clone());
        if let Some(n) = a.name.as_deref().filter(|n| !n.is_empty()) {
            v.push(n.to_string());
            v.push(a.to_string());
        }
    }
    v
}

fn starts_ci(h: &str, n: &str) -> bool {
    h.to_lowercase().starts_with(&n.to_lowercase())
}

fn ends_ci(h: &str, n: &str) -> bool {
    h.to_lowercase().ends_with(&n.to_lowercase())
}

impl FilterCondition {
    pub fn matches(&self, m: &Message) -> bool {
        let candidates: Vec<String> = match &self.field {
            FilterField::All => return true,
            FilterField::Tag => {
                let has = m
                    .tags
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(self.value.trim()));
                return match self.op {
                    FilterOp::NotContains | FilterOp::IsNot => !has,
                    FilterOp::Contains | FilterOp::Is => has,
                    _ => false,
                };
            }
            FilterField::HasAttachment => {
                let has = !m.attachments.is_empty();
                return match self.op {
                    FilterOp::IsNot | FilterOp::NotContains => !has,
                    _ => has,
                };
            }
            FilterField::Size => {
                let kb = m.size / 1024;
                let v: u64 = self.value.trim().parse().unwrap_or(0);
                return match self.op {
                    FilterOp::GreaterThan => kb > v,
                    FilterOp::LessThan => kb < v,
                    FilterOp::Is => kb == v,
                    FilterOp::IsNot => kb != v,
                    _ => false,
                };
            }
            FilterField::From => addr_strings(&m.from),
            FilterField::To => addr_strings(&m.to),
            FilterField::Cc => addr_strings(&m.cc),
            FilterField::ToOrCc => {
                let mut v = addr_strings(&m.to);
                v.extend(addr_strings(&m.cc));
                v
            }
            FilterField::Subject => vec![m.subject.clone()],
            FilterField::Body => {
                let mut v = vec![m.text_body.clone()];
                if let Some(h) = &m.html_body {
                    v.push(h.clone());
                }
                v
            }
            FilterField::Header(name) => m
                .headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
                .collect(),
        };
        let val = self.value.trim();
        let any = |f: &dyn Fn(&str) -> bool| candidates.iter().any(|c| f(c));
        match self.op {
            FilterOp::Contains => any(&|c| contains_ci(c, val)),
            FilterOp::NotContains => !any(&|c| contains_ci(c, val)),
            FilterOp::Is => any(&|c| c.trim().to_lowercase() == val.to_lowercase()),
            FilterOp::IsNot => !any(&|c| c.trim().to_lowercase() == val.to_lowercase()),
            FilterOp::BeginsWith => any(&|c| starts_ci(c.trim(), val)),
            FilterOp::EndsWith => any(&|c| ends_ci(c.trim(), val)),
            FilterOp::GreaterThan | FilterOp::LessThan => false,
        }
    }
}

/// Where a filtered message ends up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilterDest {
    Folder(String),
    Junk,
    Trash,
}

/// The combined outcome of all rules for one message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterPlan {
    /// Names of the rules that matched, in order.
    pub matched: Vec<String>,
    pub set: Flags,
    pub clear: Flags,
    /// Tag keywords to add.
    pub add_tags: Vec<String>,
    pub dest: Option<FilterDest>,
}

impl FilterPlan {
    pub fn is_empty(&self) -> bool {
        self.matched.is_empty()
    }
    /// Apply the flag part of the plan to `flags`.
    pub fn apply_flags(&self, mut flags: Flags) -> Flags {
        flags.remove(self.clear);
        flags.insert(self.set);
        flags
    }
}

/// Evaluate `rules` against `m` (see module docs for semantics).
pub fn evaluate(rules: &[FilterRule], account: Option<&str>, m: &Message) -> FilterPlan {
    let mut plan = FilterPlan::default();
    for r in rules {
        if !r.enabled || !r.applies_to(account) || !r.matches(m) {
            continue;
        }
        plan.matched.push(r.name.clone());
        let mut stop = false;
        for a in &r.actions {
            match a {
                FilterAction::MarkRead => {
                    plan.set.insert(Flags::SEEN);
                    plan.clear.remove(Flags::SEEN);
                }
                FilterAction::MarkUnread => {
                    plan.clear.insert(Flags::SEEN);
                    plan.set.remove(Flags::SEEN);
                }
                FilterAction::MarkFlagged => plan.set.insert(Flags::FLAGGED),
                FilterAction::AddTag(t) => {
                    if !plan.add_tags.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                        plan.add_tags.push(t.clone());
                    }
                }
                FilterAction::Stop => stop = true,
                FilterAction::MoveTo(f) if plan.dest.is_none() => {
                    plan.dest = Some(FilterDest::Folder(f.clone()))
                }
                FilterAction::MarkJunk if plan.dest.is_none() => plan.dest = Some(FilterDest::Junk),
                FilterAction::Delete if plan.dest.is_none() => plan.dest = Some(FilterDest::Trash),
                _ => {}
            }
        }
        if stop || r.actions.iter().any(FilterAction::files) {
            break;
        }
    }
    plan
}

// ---------------------------------------------------------------- storage

pub fn load_filters(dir: &Path) -> Vec<FilterRule> {
    match crate::secure::read_profile_bytes(dir, &dir.join(FILE)) {
        Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

pub fn save_filters(dir: &Path, rules: &[FilterRule]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    crate::secure::write_profile_bytes(
        dir,
        &dir.join(FILE),
        &serde_json::to_vec_pretty(&rules).unwrap(),
        true,
    )
}

// ---------------------------------------------------------------- CLI syntax

/// Parse `FIELD OP VALUE`, e.g. `from contains @list.org`,
/// `header:List-Id is <x.y>`, `size gt 1024`, `attachment is`, `all`.
pub fn parse_condition(s: &str) -> Result<FilterCondition, String> {
    let s = s.trim();
    let (field_s, rest) = s.split_once(char::is_whitespace).unwrap_or((s, ""));
    let field = match field_s.to_ascii_lowercase().as_str() {
        "from" => FilterField::From,
        "to" => FilterField::To,
        "cc" => FilterField::Cc,
        "to-or-cc" => FilterField::ToOrCc,
        "subject" => FilterField::Subject,
        "body" => FilterField::Body,
        "size" => FilterField::Size,
        "attachment" => FilterField::HasAttachment,
        "tag" => FilterField::Tag,
        "all" => {
            return Ok(FilterCondition {
                field: FilterField::All,
                op: FilterOp::Is,
                value: String::new(),
            })
        }
        f => match f.strip_prefix("header:") {
            Some(_) if field_s.len() > 7 => FilterField::Header(field_s[7..].to_string()),
            _ => {
                return Err(format!(
                "unknown filter field '{}' (from|to|cc|to-or-cc|subject|body|header:NAME|size|attachment|tag|all)",
                field_s
            ))
            }
        },
    };
    let rest = rest.trim_start();
    let (op_s, value) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let op = match op_s.to_ascii_lowercase().as_str() {
        "contains" => FilterOp::Contains,
        "not-contains" => FilterOp::NotContains,
        "is" => FilterOp::Is,
        "is-not" => FilterOp::IsNot,
        "begins-with" => FilterOp::BeginsWith,
        "ends-with" => FilterOp::EndsWith,
        "gt" => FilterOp::GreaterThan,
        "lt" => FilterOp::LessThan,
        o => {
            return Err(format!(
                "unknown filter operator '{}' (contains|not-contains|is|is-not|begins-with|ends-with|gt|lt)",
                o
            ))
        }
    };
    let value = value.trim().trim_matches('"').to_string();
    let needs_value = !matches!(field, FilterField::HasAttachment);
    if needs_value && value.is_empty() {
        return Err(format!("filter condition '{}' needs a value", s));
    }
    if matches!(field, FilterField::Size) && value.parse::<u64>().is_err() {
        return Err("size conditions take a whole number of KB".into());
    }
    if matches!(field, FilterField::Tag)
        && !matches!(
            op,
            FilterOp::Contains | FilterOp::NotContains | FilterOp::Is | FilterOp::IsNot
        )
    {
        return Err("tag conditions take contains|not-contains|is|is-not".into());
    }
    Ok(FilterCondition { field, op, value })
}

/// Parse an action: `move-to FOLDER`, `mark-read`, `mark-unread`,
/// `flag`, `tag KEYWORD`, `junk`, `delete`, `stop`.
pub fn parse_action(s: &str) -> Result<FilterAction, String> {
    let s = s.trim();
    let (a, rest) = s.split_once(char::is_whitespace).unwrap_or((s, ""));
    let rest = rest.trim().trim_matches('"');
    Ok(match a.to_ascii_lowercase().as_str() {
        "move-to" if !rest.is_empty() => FilterAction::MoveTo(rest.to_string()),
        "move-to" => return Err("move-to needs a FOLDER".into()),
        "mark-read" => FilterAction::MarkRead,
        "mark-unread" => FilterAction::MarkUnread,
        "flag" => FilterAction::MarkFlagged,
        "tag" if crate::tags::is_valid_keyword(rest) => FilterAction::AddTag(rest.to_string()),
        "tag" => return Err("tag needs a KEYWORD (letters, digits, $-_.)".into()),
        "junk" => FilterAction::MarkJunk,
        "delete" => FilterAction::Delete,
        "stop" => FilterAction::Stop,
        o => {
            return Err(format!(
            "unknown filter action '{}' (move-to F|mark-read|mark-unread|flag|tag K|junk|delete|stop)",
            o
        ))
        }
    })
}

fn op_label(op: FilterOp) -> &'static str {
    match op {
        FilterOp::Contains => "contains",
        FilterOp::NotContains => "not-contains",
        FilterOp::Is => "is",
        FilterOp::IsNot => "is-not",
        FilterOp::BeginsWith => "begins-with",
        FilterOp::EndsWith => "ends-with",
        FilterOp::GreaterThan => "gt",
        FilterOp::LessThan => "lt",
    }
}

impl std::fmt::Display for FilterCondition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let field = match &self.field {
            FilterField::All => return write!(f, "all"),
            FilterField::From => "from".to_string(),
            FilterField::To => "to".to_string(),
            FilterField::Cc => "cc".to_string(),
            FilterField::ToOrCc => "to-or-cc".to_string(),
            FilterField::Subject => "subject".to_string(),
            FilterField::Body => "body".to_string(),
            FilterField::Size => "size".to_string(),
            FilterField::HasAttachment => "attachment".to_string(),
            FilterField::Tag => "tag".to_string(),
            FilterField::Header(h) => format!("header:{}", h),
        };
        write!(f, "{} {}", field, op_label(self.op))?;
        if !self.value.is_empty() {
            write!(f, " {}", self.value)?;
        }
        Ok(())
    }
}

impl std::fmt::Display for FilterAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FilterAction::MoveTo(d) => write!(f, "move-to {}", d),
            FilterAction::MarkRead => write!(f, "mark-read"),
            FilterAction::MarkUnread => write!(f, "mark-unread"),
            FilterAction::MarkFlagged => write!(f, "flag"),
            FilterAction::AddTag(t) => write!(f, "tag {}", t),
            FilterAction::MarkJunk => write!(f, "junk"),
            FilterAction::Delete => write!(f, "delete"),
            FilterAction::Stop => write!(f, "stop"),
        }
    }
}

// ---------------------------------------------------------------- Thunderbird import

/// Result of importing a Thunderbird `msgFilterRules.dat`.
#[derive(Debug, Default)]
pub struct TbImport {
    pub rules: Vec<FilterRule>,
    /// Human-readable notes about skipped rules/conditions/actions.
    pub warnings: Vec<String>,
}

fn unescape_tb(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            if let Some(n) = it.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `imap://user%40host@imap.host/INBOX/Lists` → `Lists` under Inbox
/// mapping; `mailbox://nobody@Local%20Folders/Lists` → `Lists`.
pub fn tb_folder_uri_to_local(uri: &str) -> Option<String> {
    let rest = uri.split_once("://")?.1;
    let path = rest.split_once('/')?.1;
    let path = percent_decode(path);
    if path.is_empty() {
        return None;
    }
    Some(crate::local_folder_for_remote(&path))
}

/// One parsed TB term: (attribute, attribute was quoted, op, value).
/// Custom headers are the quoted attributes (`("List-Id",contains,x)`).
type TbTerm = (String, bool, String, String);

/// Split Thunderbird's `condition="AND (a,b,c) AND (d,e,"f,g")"`.
fn tb_conditions(s: &str) -> (bool, Vec<TbTerm>) {
    let s = s.trim();
    if s.eq_ignore_ascii_case("ALL") {
        return (
            false,
            vec![("all".into(), false, String::new(), String::new())],
        );
    }
    let mut any = false;
    let mut out = Vec::new();
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c != '(' {
            if s[i..].starts_with("OR ") {
                any = true;
            }
            continue;
        }
        // Read until the matching ')' outside quotes.
        let mut parts: Vec<String> = vec![String::new()];
        let mut in_q = false;
        let mut attr_quoted = false;
        while let Some((_, c)) = chars.next() {
            match c {
                '"' if parts.len() == 1 && parts[0].is_empty() && !in_q => {
                    in_q = true;
                    attr_quoted = true;
                }
                '\\' if in_q => {
                    if let Some((_, n)) = chars.next() {
                        parts.last_mut().unwrap().push(n);
                    }
                }
                '"' => in_q = !in_q,
                ',' if !in_q && parts.len() < 3 => parts.push(String::new()),
                ')' if !in_q => break,
                c => parts.last_mut().unwrap().push(c),
            }
        }
        while parts.len() < 3 {
            parts.push(String::new());
        }
        out.push((
            parts[0].clone(),
            attr_quoted,
            parts[1].clone(),
            parts[2].clone(),
        ));
    }
    (any, out)
}

fn tb_condition(attr: &str, quoted: bool, op: &str, value: &str) -> Option<FilterCondition> {
    let field = match attr.to_ascii_lowercase().as_str() {
        "all" => FilterField::All,
        "from" => FilterField::From,
        "to" => FilterField::To,
        "cc" => FilterField::Cc,
        "to or cc" => FilterField::ToOrCc,
        "subject" => FilterField::Subject,
        "body" => FilterField::Body,
        "size" => FilterField::Size,
        "has attachment status" => FilterField::HasAttachment,
        "tag" => FilterField::Tag,
        _ if quoted && !attr.trim().is_empty() => FilterField::Header(attr.trim().to_string()),
        _ => return None,
    };
    if field == FilterField::All {
        return Some(FilterCondition {
            field,
            op: FilterOp::Is,
            value: String::new(),
        });
    }
    let op = match op.to_ascii_lowercase().as_str() {
        "contains" => FilterOp::Contains,
        "doesn't contain" => FilterOp::NotContains,
        "is" => FilterOp::Is,
        "isn't" => FilterOp::IsNot,
        "begins with" => FilterOp::BeginsWith,
        "ends with" => FilterOp::EndsWith,
        "is greater than" => FilterOp::GreaterThan,
        "is less than" => FilterOp::LessThan,
        _ => return None,
    };
    let mut value = value.to_string();
    if field == FilterField::HasAttachment {
        // TB value is "true"/"false"; fold into the operator.
        let want = !value.eq_ignore_ascii_case("false");
        let positive = (op == FilterOp::Is) == want;
        return Some(FilterCondition {
            field,
            op: if positive {
                FilterOp::Is
            } else {
                FilterOp::IsNot
            },
            value: String::new(),
        });
    }
    if field == FilterField::Size {
        value = value.trim().to_string();
    }
    Some(FilterCondition { field, op, value })
}

/// Parse a Thunderbird `msgFilterRules.dat`. Unsupported conditions
/// or actions are reported in `warnings`; a rule left without any
/// condition or action is skipped. Imported rules are scoped to
/// `account` when given.
pub fn import_thunderbird(text: &str, account: Option<&str>) -> TbImport {
    struct Raw {
        name: String,
        enabled: bool,
        actions: Vec<(String, Option<String>)>,
        condition: String,
    }
    let mut raws: Vec<Raw> = Vec::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        let v = unescape_tb(
            v.strip_prefix('"')
                .and_then(|x| x.strip_suffix('"'))
                .unwrap_or(v),
        );
        match k.trim() {
            "name" => raws.push(Raw {
                name: v,
                enabled: true,
                actions: Vec::new(),
                condition: String::new(),
            }),
            "enabled" => {
                if let Some(r) = raws.last_mut() {
                    r.enabled = v == "yes";
                }
            }
            "action" => {
                if let Some(r) = raws.last_mut() {
                    r.actions.push((v, None));
                }
            }
            "actionValue" => {
                if let Some((_, val)) = raws.last_mut().and_then(|r| r.actions.last_mut()) {
                    *val = Some(v);
                }
            }
            "condition" => {
                if let Some(r) = raws.last_mut() {
                    r.condition = v;
                }
            }
            _ => {}
        }
    }
    let mut out = TbImport::default();
    for raw in raws {
        let (any, conds) = tb_conditions(&raw.condition);
        let mut conditions = Vec::new();
        for (a, quoted, o, v) in conds {
            match tb_condition(&a, quoted, &o, &v) {
                Some(c) => conditions.push(c),
                None => out.warnings.push(format!(
                    "{}: skipped unsupported condition ({}, {}, {})",
                    raw.name, a, o, v
                )),
            }
        }
        let mut actions = Vec::new();
        for (a, v) in &raw.actions {
            let act = match a.as_str() {
                "Move to folder" => v
                    .as_deref()
                    .and_then(tb_folder_uri_to_local)
                    .map(FilterAction::MoveTo),
                "Mark read" => Some(FilterAction::MarkRead),
                "Mark unread" => Some(FilterAction::MarkUnread),
                "Mark flagged" => Some(FilterAction::MarkFlagged),
                "AddTag" => v
                    .as_deref()
                    .filter(|k| crate::tags::is_valid_keyword(k))
                    .map(|k| FilterAction::AddTag(k.to_string())),
                "Delete" => Some(FilterAction::Delete),
                "Stop execution" => Some(FilterAction::Stop),
                "JunkScore" if v.as_deref() == Some("100") => Some(FilterAction::MarkJunk),
                _ => None,
            };
            match act {
                Some(x) => actions.push(x),
                None => out.warnings.push(format!(
                    "{}: skipped unsupported action '{}'{}",
                    raw.name,
                    a,
                    v.as_deref()
                        .map(|v| format!(" ({})", v))
                        .unwrap_or_default()
                )),
            }
        }
        // A partially imported AND rule would match more than it should;
        // a partially imported OR rule would match less (safe).
        let dropped_and = !any && conditions.len() < tb_conditions(&raw.condition).1.len();
        if conditions.is_empty() || actions.is_empty() || dropped_and {
            out.warnings.push(format!(
                "{}: rule skipped (nothing it can safely do)",
                raw.name
            ));
            continue;
        }
        out.rules.push(FilterRule {
            name: raw.name,
            enabled: raw.enabled,
            accounts: account.map(|a| vec![a.to_string()]).unwrap_or_default(),
            match_any: any,
            conditions,
            actions,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg() -> Message {
        Message {
            id: "k".into(),
            folder: "Inbox".into(),
            size: 4096,
            from: vec![MailAddress::named("Rust Users", "announce@rust-lang.org")],
            to: vec![MailAddress::plain("me@example.com")],
            cc: vec![MailAddress::plain("team@example.com")],
            subject: "[rust] Weekly digest".into(),
            text_body: "This week in Rust".into(),
            headers: vec![("List-Id".into(), "<users.rust-lang.org>".into())],
            ..Default::default()
        }
    }

    fn rule(name: &str, conds: &[&str], acts: &[&str]) -> FilterRule {
        FilterRule {
            name: name.into(),
            enabled: true,
            accounts: vec![],
            match_any: false,
            conditions: conds.iter().map(|c| parse_condition(c).unwrap()).collect(),
            actions: acts.iter().map(|a| parse_action(a).unwrap()).collect(),
        }
    }

    #[test]
    fn conditions_match_fields_and_ops() {
        let m = msg();
        for (c, want) in [
            ("from contains rust-lang", true),
            ("from is announce@rust-lang.org", true),
            ("from is rust-lang.org", false),
            ("from contains Rust Users", true),
            ("from ends-with @rust-lang.org", true),
            ("to contains team", false),
            ("to-or-cc contains team", true),
            ("cc is team@example.com", true),
            ("subject begins-with [rust]", true),
            ("subject not-contains digest", false),
            ("body contains this week", true),
            ("header:list-id contains users.rust-lang", true),
            ("header:X-Missing is-not anything", true),
            ("size gt 3", true),
            ("size lt 3", false),
            ("attachment is", false),
            ("attachment is-not", true),
            ("all", true),
        ] {
            assert_eq!(parse_condition(c).unwrap().matches(&m), want, "{}", c);
        }
    }

    #[test]
    fn parse_errors_are_reported() {
        assert!(parse_condition("nope contains x").is_err());
        assert!(parse_condition("from frobs x").is_err());
        assert!(parse_condition("from contains").is_err());
        assert!(parse_condition("size gt big").is_err());
        assert!(parse_action("move-to").is_err());
        assert!(parse_action("forward x").is_err());
    }

    #[test]
    fn display_round_trips() {
        for c in [
            "from contains a b",
            "header:List-Id is <x>",
            "attachment is",
            "all",
        ] {
            assert_eq!(parse_condition(c).unwrap().to_string(), c);
        }
        for a in ["move-to Lists/Rust", "flag", "stop"] {
            assert_eq!(parse_action(a).unwrap().to_string(), a);
        }
    }

    #[test]
    fn evaluation_order_flags_and_first_filing_wins() {
        let m = msg();
        let rules = vec![
            rule("flag it", &["subject contains digest"], &["flag"]),
            rule("disabled", &["all"], &["delete"]),
            rule(
                "lists",
                &["from contains rust-lang"],
                &["mark-read", "move-to Lists"],
            ),
            rule("later", &["all"], &["move-to Other", "mark-unread"]),
        ];
        let mut rules = rules;
        rules[1].enabled = false;
        let p = evaluate(&rules, Some("acct"), &m);
        assert_eq!(p.matched, vec!["flag it", "lists"]);
        assert_eq!(p.dest, Some(FilterDest::Folder("Lists".into())));
        let f = p.apply_flags(Flags::default());
        assert!(f.contains(Flags::SEEN) && f.contains(Flags::FLAGGED));
    }

    #[test]
    fn stop_and_account_scope_and_match_any() {
        let m = msg();
        let mut scoped = rule("other acct", &["all"], &["delete"]);
        scoped.accounts = vec!["work".into()];
        let mut any = rule(
            "any",
            &["subject contains nope", "to contains me@"],
            &["flag", "stop"],
        );
        any.match_any = true;
        let rules = vec![scoped, any, rule("after stop", &["all"], &["junk"])];
        let p = evaluate(&rules, Some("home"), &m);
        assert_eq!(p.matched, vec!["any"]);
        assert_eq!(p.dest, None);
        // The scoped rule runs for its own account only.
        assert_eq!(
            evaluate(&rules, Some("work"), &m).dest,
            Some(FilterDest::Trash)
        );
        // Without an account, scoped rules never run.
        assert_eq!(evaluate(&rules, None, &m).matched, vec!["any"]);
    }

    #[test]
    fn json_round_trip() {
        let r = vec![rule(
            "x",
            &["header:List-Id contains y", "size gt 10"],
            &["move-to A/B", "junk"],
        )];
        let s = serde_json::to_string(&r).unwrap();
        let back: Vec<FilterRule> = serde_json::from_str(&s).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn tag_condition_and_action() {
        let mut m = msg();
        m.tags = vec!["$label2".into()];
        let r = vec![
            rule("work", &["tag is $LABEL2"], &["tag todo", "tag $label1"]),
            rule("untagged", &["tag not-contains $label2"], &["flag"]),
        ];
        let plan = evaluate(&r, None, &m);
        assert_eq!(plan.matched, vec!["work".to_string()]);
        assert_eq!(
            plan.add_tags,
            vec!["todo".to_string(), "$label1".to_string()]
        );
        assert!(parse_condition("tag gt 3").is_err());
        assert!(parse_action("tag bad tag").is_err());
        assert_eq!(parse_action("tag todo").unwrap().to_string(), "tag todo");
        assert_eq!(
            parse_condition("tag is todo").unwrap().to_string(),
            "tag is todo"
        );
    }

    #[test]
    fn imports_thunderbird_rules() {
        let dat = r#"version="9"
logging="no"
name="Rust list"
enabled="yes"
type="17"
action="Move to folder"
actionValue="imap://me%40example.com@imap.example.com/INBOX/Lists/Rust"
action="Mark read"
condition="AND (from,contains,rust-lang.org) AND (subject,begins with,\"[rust], weekly\")"
name="Off"
enabled="no"
type="17"
action="Delete"
condition="OR (\"List-Id\",contains,spam) OR (body,contains,viagra)"
name="Tagger"
enabled="yes"
type="17"
action="AddTag"
actionValue="$label1"
condition="ALL"
name="Partial AND"
enabled="yes"
type="17"
action="Mark flagged"
condition="AND (date,is before,01-Jan-2020) AND (from,contains,x)"
name="Big local"
enabled="yes"
type="17"
action="Move to folder"
actionValue="mailbox://nobody@Local%20Folders/Big%20Stuff"
action="Stop execution"
condition="AND (size,is greater than,5000) AND (has attachment status,isn't,false)"
"#;
        let imp = import_thunderbird(dat, Some("acct"));
        let names: Vec<_> = imp.rules.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["Rust list", "Off", "Tagger", "Big local"]);
        let r = &imp.rules[0];
        assert_eq!(r.accounts, vec!["acct"]);
        assert_eq!(r.conditions[1].value, "[rust], weekly");
        assert_eq!(r.conditions[1].op, FilterOp::BeginsWith);
        assert_eq!(
            r.actions,
            vec![
                FilterAction::MoveTo("INBOX/Lists/Rust".into()),
                FilterAction::MarkRead
            ]
        );
        assert!(!imp.rules[1].enabled && imp.rules[1].match_any);
        assert_eq!(
            imp.rules[1].conditions[0].field,
            FilterField::Header("List-Id".into())
        );
        assert_eq!(
            imp.rules[2].actions,
            vec![FilterAction::AddTag("$label1".into())]
        );
        let big = &imp.rules[3];
        assert_eq!(big.actions[0], FilterAction::MoveTo("Big Stuff".into()));
        assert_eq!(
            big.conditions[1],
            FilterCondition {
                field: FilterField::HasAttachment,
                op: FilterOp::Is,
                value: String::new()
            }
        );
        assert!(!imp.warnings.iter().any(|w| w.contains("AddTag")));
        assert!(imp.warnings.iter().any(|w| w.starts_with("Partial AND")));
    }
}
