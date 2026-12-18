// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Compose-window state and pure helpers (reply/forward prefill,
//! recipient parsing). The window itself lives in main.rs; everything
//! testable without a display is here.

use rustbird_core::*;
use rustbird_store::Store;
use std::path::PathBuf;
use std::sync::Arc;

/// A compose attachment held by reference, never by copied bytes:
/// files stay on disk, forwarded attachments stay in the store and are
/// decoded only when the message is built for sending. Cloning a
/// `ComposeAttachment` is metadata-only.
#[derive(Clone, Debug)]
pub enum ComposeAttachment {
    /// Picked from disk; read at send time.
    File { path: PathBuf, size: u64 },
    /// Carried over from a stored message; decoded via the store at
    /// send time by part index.
    Stored {
        folder: String,
        id: String,
        part_index: usize,
        filename: Option<String>,
        size: u64,
    },
    /// Already-materialized attachment (e.g. from an in-memory message).
    Memory(Arc<Attachment>),
}

impl ComposeAttachment {
    pub fn from_path(path: PathBuf) -> Self {
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        ComposeAttachment::File { path, size }
    }

    pub fn filename(&self) -> Option<&str> {
        match self {
            ComposeAttachment::File { path, .. } => path.file_name().and_then(|s| s.to_str()),
            ComposeAttachment::Stored { filename, .. } => filename.as_deref(),
            ComposeAttachment::Memory(a) => a.filename.as_deref(),
        }
    }

    pub fn size(&self) -> u64 {
        match self {
            ComposeAttachment::File { size, .. } => *size,
            ComposeAttachment::Stored { size, .. } => *size,
            ComposeAttachment::Memory(a) => a.size(),
        }
    }

    /// Materialize bytes for `build_message` (send/draft time only).
    pub fn resolve(&self, store: &Store) -> Result<Attachment, String> {
        match self {
            ComposeAttachment::File { path, .. } => {
                let data =
                    std::fs::read(path).map_err(|e| format!("read {}: {}", path.display(), e))?;
                Ok(Attachment {
                    filename: path.file_name().map(|s| s.to_string_lossy().into_owned()),
                    content_type: "application/octet-stream".into(),
                    data,
                    content_id: None,
                    decoded_size: None,
                    part_index: None,
                })
            }
            ComposeAttachment::Stored {
                folder,
                id,
                part_index,
                ..
            } => store
                .read_attachment(folder, id, *part_index)
                .map_err(|e| e.to_string()),
            ComposeAttachment::Memory(a) => Ok((**a).clone()),
        }
    }
}

pub const CUSTOM_FROM_INVALID: &str =
    "Enter a valid sender address (for example, Name <you@example.com>).";
pub const CUSTOM_FROM_WARNING: &str =
    "Custom sender addresses may be rejected by your mail server, as Thunderbird warns.";
pub const RECIPIENT_INVALID: &str =
    "Enter a valid email address (for example, name@example.com).";

fn valid_email_addr(email: &str) -> bool {
    let email = email.trim();
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    !(local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || email.chars().any(|c| c.is_whitespace())
        || email.starts_with('.')
        || email.ends_with('.')
        || domain.starts_with('.')
        || domain.ends_with('.'))
}

/// Parse a Thunderbird-style custom From value (`address` or
/// `Display Name <address>`) into exactly one mailbox.
pub fn parse_custom_sender(text: &str) -> Result<MailAddress, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains('\r') || trimmed.contains('\n') {
        return Err(CUSTOM_FROM_INVALID.into());
    }
    let addrs = rustbird_mime::parse_address_list(trimmed);
    if addrs.len() != 1 {
        return Err(CUSTOM_FROM_INVALID.into());
    }
    let a = addrs.into_iter().next().unwrap();
    if !valid_email_addr(&a.email) {
        return Err(CUSTOM_FROM_INVALID.into());
    }
    if a.name
        .as_deref()
        .is_some_and(|n| n.contains('\r') || n.contains('\n'))
    {
        return Err(CUSTOM_FROM_INVALID.into());
    }
    Ok(a)
}

/// Parse one recipient (`address`, `Name <address>` or `Name address`).
pub fn parse_recipient(text: &str) -> Result<MailAddress, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains('\r') || trimmed.contains('\n') {
        return Err(RECIPIENT_INVALID.into());
    }
    // Reject junk after a bare address, which `parse_address_list` would
    // otherwise silently drop.
    if !trimmed.contains('<') {
        let toks: Vec<&str> = trimmed.split_whitespace().collect();
        let Some(pos) = toks.iter().rposition(|t| t.contains('@')) else {
            return Err(RECIPIENT_INVALID.into());
        };
        if pos + 1 != toks.len() {
            return Err(RECIPIENT_INVALID.into());
        }
    }
    let addrs = rustbird_mime::parse_address_list(trimmed);
    if addrs.len() != 1 {
        return Err(RECIPIENT_INVALID.into());
    }
    let a = addrs.into_iter().next().unwrap();
    if !valid_email_addr(&a.email) {
        return Err(RECIPIENT_INVALID.into());
    }
    if a.name
        .as_deref()
        .is_some_and(|n| n.contains('\r') || n.contains('\n'))
    {
        return Err(RECIPIENT_INVALID.into());
    }
    Ok(a)
}

/// Parse a comma/semicolon separated recipient list used by To/Cc/Bcc.
pub fn parse_recipient_list(text: &str) -> Result<Vec<MailAddress>, String> {
    let mut out = Vec::new();
    for chunk in text.split(|c| c == ',' || c == ';') {
        let chunk = chunk.trim();
        if chunk.is_empty() {
            continue;
        }
        out.push(parse_recipient(chunk)?);
    }
    if out.is_empty() {
        return Err(RECIPIENT_INVALID.into());
    }
    Ok(out)
}

// ---------------------------------------------------------- body formatting

/// Formatting operations offered by the compose toolbar. The body editor
/// keeps lightweight Markdown-style markers (`**bold**`, `*italic*`,
/// `__underline__`, `~~strike~~`, `- ` / `1. ` lists, `> ` quotes) and
/// converts them to HTML when the message is built, keeping a clean plain
/// text fallback as well.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyFormat {
    Bold,
    Italic,
    Underline,
    Strike,
    BulletList,
    NumberedList,
    Quote,
    Clear,
}

fn clamp_char_boundary(text: &str, mut pos: usize) -> usize {
    pos = pos.min(text.len());
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

fn selection(text: &str, range: std::ops::Range<usize>) -> (usize, usize) {
    let start = clamp_char_boundary(text, range.start);
    let end = clamp_char_boundary(text, range.end).max(start);
    (start, end)
}

fn wrap_inline(text: &str, sel: std::ops::Range<usize>, marker: &str) -> (String, std::ops::Range<usize>) {
    let (start, end) = selection(text, sel);
    let m = marker.len();
    let selected = &text[start..end];
    // Already wrapped directly around the selection?
    if start >= m && text[..start].ends_with(marker) && text[end..].starts_with(marker) {
        let mut out = String::with_capacity(text.len() - 2 * m);
        out.push_str(&text[..start - m]);
        out.push_str(selected);
        out.push_str(&text[end + m..]);
        return (out, (start - m)..(end - m));
    }
    // The selection itself includes the markers.
    if selected.len() >= 2 * m && selected.starts_with(marker) && selected.ends_with(marker) {
        let inner = &selected[m..selected.len() - m];
        let mut out = String::with_capacity(text.len() - 2 * m);
        out.push_str(&text[..start]);
        out.push_str(inner);
        out.push_str(&text[end..]);
        return (out, start..(start + inner.len()));
    }
    let mut out = String::with_capacity(text.len() + 2 * m);
    out.push_str(&text[..start]);
    out.push_str(marker);
    out.push_str(selected);
    out.push_str(marker);
    out.push_str(&text[end..]);
    let new_sel = (start + m)..(end + m);
    (out, new_sel)
}

fn line_bounds(text: &str, range: std::ops::Range<usize>) -> (usize, usize) {
    let (start, end) = selection(text, range);
    let block_start = text[..start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let mut block_end = if end == 0 {
        0
    } else if end > start && text[..end].ends_with('\n') {
        // If the selection ends exactly at a line start, don't drag the
        // next line in.
        end - 1
    } else {
        text[end..]
            .find('\n')
            .map(|i| end + i)
            .unwrap_or(text.len())
    };
    if block_end < block_start {
        block_end = block_start;
    }
    (block_start, block_end)
}

fn split_indent(line: &str) -> (&str, &str) {
    let idx = line
        .char_indices()
        .find(|(_, c)| !matches!(c, ' ' | '\t'))
        .map(|(i, _)| i)
        .unwrap_or(line.len());
    line.split_at(idx)
}

fn strip_list_prefix(rest: &str) -> &str {
    if let Some(r) = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("• "))
    {
        return r;
    }
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 {
        if let Some(r) = rest[digits..].strip_prefix(". ") {
            return r;
        }
    }
    rest
}

fn has_bullet_prefix(rest: &str) -> bool {
    rest.starts_with("- ") || rest.starts_with("* ") || rest.starts_with("• ")
}

fn has_ordered_prefix(rest: &str) -> bool {
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && rest[digits..].starts_with(". ")
}

fn apply_line_format(
    text: &str,
    sel: std::ops::Range<usize>,
    kind: u8,
) -> (String, std::ops::Range<usize>) {
    let (start, end) = line_bounds(text, sel);
    let block = &text[start..end];
    let lines: Vec<&str> = block.split('\n').collect();
    let nonempty: Vec<(&str, &str)> = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| split_indent(l))
        .collect();
    if nonempty.is_empty() {
        let prefix = match kind {
            0 => "- ",
            1 => "1. ",
            _ => "> ",
        };
        let mut out = String::with_capacity(text.len() + prefix.len());
        out.push_str(&text[..start]);
        out.push_str(prefix);
        out.push_str(&text[end..]);
        let cursor = start + prefix.len();
        return (out, cursor..cursor);
    }
    let all =
        |f: fn(&str) -> bool| !nonempty.is_empty() && nonempty.iter().all(|(_, r)| f(r));
    let remove = match kind {
        0 => all(has_bullet_prefix),
        1 => all(has_ordered_prefix),
        _ => all(|r| r.starts_with("> ")),
    };
    let mut out_lines: Vec<String> = Vec::with_capacity(lines.len());
    let mut counter = 1usize;
    for line in &lines {
        let (indent, rest) = split_indent(line);
        if line.trim().is_empty() {
            out_lines.push((*line).to_string());
            continue;
        }
        match kind {
            0 => {
                if remove {
                    out_lines.push(format!("{}{}", indent, strip_list_prefix(rest)));
                } else {
                    out_lines.push(format!("{}- {}", indent, strip_list_prefix(rest)));
                }
            }
            1 => {
                if remove {
                    out_lines.push(format!("{}{}", indent, strip_list_prefix(rest)));
                } else {
                    out_lines.push(format!("{}{}. {}", indent, counter, strip_list_prefix(rest)));
                    counter += 1;
                }
            }
            _ => {
                if remove {
                    out_lines.push(format!("{}{}", indent, rest.strip_prefix("> ").unwrap_or(rest)));
                } else {
                    out_lines.push(format!("{}> {}", indent, rest));
                }
            }
        }
    }
    let new_block = out_lines.join("\n");
    let mut out = String::with_capacity(text.len() - block.len() + new_block.len());
    out.push_str(&text[..start]);
    out.push_str(&new_block);
    out.push_str(&text[end..]);
    let new_end = start + new_block.len();
    (out, start..new_end)
}

/// Remove inline markers from plain text.
pub fn strip_inline_markers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        let mut handled = false;
        for marker in ["**", "__", "~~", "*"] {
            if rest.starts_with(marker) {
                let after = &rest[marker.len()..];
                if let Some(end) = after.find(marker) {
                    if end > 0 {
                        let inner = &after[..end];
                        out.push_str(&strip_inline_markers(inner));
                        i += marker.len() + end + marker.len();
                        handled = true;
                        break;
                    }
                }
            }
        }
        if handled {
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_plain_line(line: &str) -> String {
    strip_inline_markers(line)
}

fn strip_format_line(line: &str) -> String {
    let (indent, rest) = split_indent(line);
    let mut quotes = String::new();
    let mut rest = rest;
    while let Some(r) = rest.strip_prefix("> ") {
        quotes.push_str("> ");
        rest = r;
    }
    format!(
        "{}{}{}",
        indent,
        quotes,
        strip_inline_markers(strip_list_prefix(rest))
    )
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

fn inline_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        let mut handled = false;
        for (marker, open, close) in [
            ("**", "<strong>", "</strong>"),
            ("__", "<u>", "</u>"),
            ("~~", "<s>", "</s>"),
            ("*", "<em>", "</em>"),
        ] {
            if rest.starts_with(marker) {
                let after = &rest[marker.len()..];
                if let Some(end) = after.find(marker) {
                    if end > 0 {
                        let inner = &after[..end];
                        out.push_str(open);
                        out.push_str(&inline_html(inner));
                        out.push_str(close);
                        i += marker.len() + end + marker.len();
                        handled = true;
                        break;
                    }
                }
            }
        }
        if handled {
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push_str(&escape_html(ch.encode_utf8(&mut [0u8; 4])));
        i += ch.len_utf8();
    }
    out
}

/// Convert the compose editor body to HTML (used for the sent HTML part and
/// for the Preview toggle).
pub fn body_to_html(body: &str) -> String {
    let text = body.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        let (_, rest) = split_indent(line);
        if let Some(q) = rest.strip_prefix("> ") {
            let mut inner = vec![q.to_string()];
            i += 1;
            while i < lines.len() {
                let (_, r) = split_indent(lines[i]);
                if let Some(q) = r.strip_prefix("> ") {
                    inner.push(q.to_string());
                    i += 1;
                } else {
                    break;
                }
            }
            out.push_str("<blockquote><p>");
            out.push_str(
                &inner
                    .iter()
                    .map(|l| inline_html(l))
                    .collect::<Vec<_>>()
                    .join("<br>"),
            );
            out.push_str("</p></blockquote>");
        } else if has_bullet_prefix(rest) {
            out.push_str("<ul>");
            while i < lines.len() && !lines[i].trim().is_empty() {
                let (_, r) = split_indent(lines[i]);
                if !has_bullet_prefix(r) {
                    break;
                }
                let item = r
                    .strip_prefix("- ")
                    .or_else(|| r.strip_prefix("* "))
                    .or_else(|| r.strip_prefix("• "))
                    .unwrap_or(r);
                out.push_str("<li>");
                out.push_str(&inline_html(item));
                out.push_str("</li>");
                i += 1;
            }
            out.push_str("</ul>");
        } else if has_ordered_prefix(rest) {
            out.push_str("<ol>");
            while i < lines.len() && !lines[i].trim().is_empty() {
                let (_, r) = split_indent(lines[i]);
                if !has_ordered_prefix(r) {
                    break;
                }
                let digits = r.chars().take_while(|c| c.is_ascii_digit()).count();
                let item = r[digits..].strip_prefix(". ").unwrap_or(&r[digits..]);
                out.push_str("<li>");
                out.push_str(&inline_html(item));
                out.push_str("</li>");
                i += 1;
            }
            out.push_str("</ol>");
        } else {
            let mut para = vec![inline_html(line)];
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                let (_, r) = split_indent(lines[i]);
                if r.starts_with("> ") || has_bullet_prefix(r) || has_ordered_prefix(r) {
                    break;
                }
                para.push(inline_html(lines[i]));
                i += 1;
            }
            out.push_str("<p>");
            out.push_str(&para.join("<br>"));
            out.push_str("</p>");
        }
    }
    out
}

/// Plain-text fallback for the formatted editor body (markers stripped,
/// quotes/lists kept readable).
pub fn body_to_plain(body: &str) -> String {
    let text = body.replace("\r\n", "\n").replace('\r', "\n");
    text.split('\n')
        .map(strip_plain_line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Apply a formatting command to `text` and the current selection.
pub fn apply_body_format(
    text: &str,
    sel: std::ops::Range<usize>,
    format: BodyFormat,
) -> (String, std::ops::Range<usize>) {
    match format {
        BodyFormat::Bold => wrap_inline(text, sel, "**"),
        BodyFormat::Italic => wrap_inline(text, sel, "*"),
        BodyFormat::Underline => wrap_inline(text, sel, "__"),
        BodyFormat::Strike => wrap_inline(text, sel, "~~"),
        BodyFormat::BulletList => apply_line_format(text, sel, 0),
        BodyFormat::NumberedList => apply_line_format(text, sel, 1),
        BodyFormat::Quote => apply_line_format(text, sel, 2),
        BodyFormat::Clear => {
            let (start, end) = line_bounds(text, sel);
            let block = &text[start..end];
            let cleared = block
                .split('\n')
                .map(strip_format_line)
                .collect::<Vec<_>>()
                .join("\n");
            let mut out = String::with_capacity(text.len());
            out.push_str(&text[..start]);
            out.push_str(&cleared);
            out.push_str(&text[end..]);
            let new_end = start + cleared.len();
            (out, start..new_end)
        }
    }
}

#[derive(Clone, Debug)]
pub struct ComposeState {
    pub account_id: String,
    /// When true the message From: is `custom_from` instead of the
    /// selected account identity; SMTP still authenticates as `account_id`.
    pub from_custom: bool,
    pub custom_from: String,
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub show_bcc: bool,
    pub subject: String,
    pub body: String,
    pub attachments: Vec<ComposeAttachment>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    /// (folder, key) of the message being replied to, set on
    /// successful send so it gains \Answered.
    pub reply_source: Option<(String, String)>,
    pub error: String,
}

impl ComposeState {
    pub fn new(account_id: String) -> Self {
        ComposeState {
            account_id,
            from_custom: false,
            custom_from: String::new(),
            to: String::new(),
            cc: String::new(),
            bcc: String::new(),
            show_bcc: false,
            subject: String::new(),
            body: String::new(),
            attachments: Vec::new(),
            error: String::new(),
            in_reply_to: None,
            references: Vec::new(),
            reply_source: None,
        }
    }

    /// Validation error for the custom From field, if custom mode is active.
    pub fn custom_from_error(&self) -> Option<String> {
        if !self.from_custom {
            return None;
        }
        parse_custom_sender(&self.custom_from).err()
    }

    /// Sender mailbox for the outgoing message (custom sender or account).
    pub fn sender_address(&self, account: &Account) -> Result<MailAddress, String> {
        if self.from_custom {
            parse_custom_sender(&self.custom_from)
        } else {
            Ok(account.identity())
        }
    }

    /// Apply a template: subject fills only an empty subject; body
    /// replaces an empty body, otherwise appends after a blank line.
    pub fn apply_template(&mut self, t: &Template) {
        if self.subject.trim().is_empty() && !t.subject.is_empty() {
            self.subject = t.subject.clone();
        }
        if self.body.trim().is_empty() {
            self.body = t.body.clone();
        } else if !t.body.trim().is_empty() {
            self.body = format!("{}\n\n{}", self.body.trim_end(), t.body.trim_end());
        }
    }

    pub fn recipients(&self) -> (Vec<MailAddress>, Vec<MailAddress>, Vec<MailAddress>) {
        (
            rustbird_mime::parse_address_list(&self.to),
            rustbird_mime::parse_address_list(&self.cc),
            rustbird_mime::parse_address_list(&self.bcc),
        )
    }

    pub fn to_message(&self, account: &Account, store: &Store) -> Result<ComposeMessage, String> {
        let (to, cc, bcc) = self.recipients();
        let from = self.sender_address(account)?;
        let ts = rustbird_mime::now_unix();
        let mut attachments = Vec::with_capacity(self.attachments.len());
        for a in &self.attachments {
            attachments.push(a.resolve(store)?);
        }
        let html = body_to_html(&self.body);
        Ok(ComposeMessage {
            from,
            to,
            cc,
            bcc,
            subject: self.subject.clone(),
            text_body: body_to_plain(&self.body),
            html_body: (!html.trim().is_empty()).then_some(html),
            attachments,
            date: Some(ts),
            message_id: Some(rustbird_mime::make_message_id(
                ts,
                (ts as u64).wrapping_mul(0x9E3779B97F4A7C15),
                &account.email,
            )),
            in_reply_to: self.in_reply_to.clone(),
            references: self.references.clone(),
            signature: account.signature.clone(),
        })
    }
}

fn quote_body(msg: &Message) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "On {} {} wrote:\n",
        msg.date.map(rustbird_mime::format_date).unwrap_or_default(),
        format_addresses(&msg.from)
    ));
    for line in msg.text_body.lines() {
        out.push_str("> ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Reply prefill: To = original sender, Subject = "Re: …", body quoted.
pub fn reply_state(account_id: String, msg: &Message, reply_all: bool) -> ComposeState {
    let mut s = ComposeState::new(account_id);
    s.to = format_addresses(&msg.from);
    if reply_all {
        let mut cc: Vec<MailAddress> = Vec::new();
        for a in msg.to.iter().chain(msg.cc.iter()) {
            if !cc.contains(a) {
                cc.push(a.clone());
            }
        }
        s.cc = format_addresses(&cc);
    }
    s.subject = if msg.subject.to_ascii_lowercase().starts_with("re:") {
        msg.subject.clone()
    } else {
        format!("Re: {}", msg.subject)
    };
    s.body = format!("\n\n{}", quote_body(msg));
    let (in_reply_to, references) = reply_threading(msg);
    s.in_reply_to = in_reply_to;
    s.references = references;
    s.reply_source = Some((msg.folder.clone(), msg.id.clone()));
    s
}

/// Forward prefill: original headers + body inline, attachments carried over.
pub fn forward_state(account_id: String, msg: &Message) -> ComposeState {
    let mut s = ComposeState::new(account_id);
    s.subject = format!("Fwd: {}", msg.subject);
    let mut body = String::from("---------- Forwarded message ----------\n");
    body.push_str(&format!(
        "From: {}\nTo: {}\n",
        format_addresses(&msg.from),
        format_addresses(&msg.to)
    ));
    if let Some(d) = msg.date {
        body.push_str(&format!("Date: {}\n", rustbird_mime::format_date(d)));
    }
    body.push_str(&format!("Subject: {}\n\n", msg.subject));
    body.push_str(&msg.text_body);
    s.body = body;
    // Carry attachments by reference: stored messages decode on demand
    // at send time; in-memory ones wrap once in an Arc.
    s.attachments = msg
        .attachments
        .iter()
        .map(|a| {
            if a.is_lazy() && !msg.id.is_empty() && !msg.folder.is_empty() {
                ComposeAttachment::Stored {
                    folder: msg.folder.clone(),
                    id: msg.id.clone(),
                    part_index: a.part_index.unwrap_or(0),
                    filename: a.filename.clone(),
                    size: a.size(),
                }
            } else {
                ComposeAttachment::Memory(Arc::new(a.clone()))
            }
        })
        .collect();
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Message {
        Message {
            from: vec![MailAddress::named("Alice A", "alice@example.com")],
            to: vec![MailAddress::plain("me@example.com")],
            cc: vec![MailAddress::plain("carol@example.com")],
            subject: "Hello there".into(),
            date: Some(880127706),
            text_body: "first line\nsecond line".into(),
            attachments: vec![Attachment {
                filename: Some("a.txt".into()),
                content_type: "text/plain".into(),
                data: b"data".to_vec(),
                content_id: None,
                decoded_size: None,
                part_index: None,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn reply_prefill() {
        let m = sample();
        let s = reply_state("me".into(), &m, false);
        assert_eq!(s.to, "Alice A <alice@example.com>");
        assert_eq!(s.subject, "Re: Hello there");
        assert!(s.body.contains("> first line"));
        assert!(s.body.contains("Alice A <alice@example.com> wrote"));
        assert!(s.cc.is_empty());

        let all = reply_state("me".into(), &m, true);
        assert!(all.cc.contains("me@example.com"), "cc={}", all.cc);
        assert!(all.cc.contains("carol@example.com"));

        let mut m2 = sample();
        m2.subject = "Re: already".into();
        assert_eq!(reply_state("me".into(), &m2, false).subject, "Re: already");
    }

    #[test]
    fn reply_threading_and_template_apply() {
        let mut m = sample();
        m.message_id = Some("parent@x".into());
        m.headers = vec![("References".into(), "<gp@x> <parent@x>".into())];
        let s = reply_state("me".into(), &m, false);
        assert_eq!(s.in_reply_to.as_deref(), Some("parent@x"));
        assert_eq!(
            s.references,
            vec!["gp@x".to_string(), "parent@x".to_string()]
        );

        let mut c = ComposeState::new("me".into());
        c.apply_template(&Template {
            name: "greet".into(),
            subject: "Hello".into(),
            body: "template body".into(),
        });
        assert_eq!(c.subject, "Hello");
        assert_eq!(c.body, "template body");
        // Non-empty subject/body are preserved; template body appends.
        c.apply_template(&Template {
            name: "sig".into(),
            subject: "Other".into(),
            body: "extra".into(),
        });
        assert_eq!(c.subject, "Hello");
        assert_eq!(c.body, "template body\n\nextra");
    }

    #[test]
    fn forward_prefill() {
        let m = sample();
        let s = forward_state("me".into(), &m);
        assert_eq!(s.subject, "Fwd: Hello there");
        assert!(s.body.contains("Forwarded message"));
        assert!(s.body.contains("first line"));
        assert_eq!(s.attachments.len(), 1);
        assert_eq!(s.attachments[0].filename(), Some("a.txt"));
    }

    #[test]
    fn recipients_parse_and_message_build() {
        let mut s = ComposeState::new("me".into());
        s.to = "alice@example.com, Bob <bob@example.com>".into();
        s.cc = "carol@example.com".into();
        s.bcc = "hidden@example.com".into();
        s.subject = "Hi".into();
        s.body = "body".into();
        let (to, cc, bcc) = s.recipients();
        assert_eq!(to.len(), 2);
        assert_eq!(cc.len(), 1);
        assert_eq!(bcc.len(), 1);
        let acc = Account {
            id: "me".into(),
            name: "Me".into(),
            email: "me@example.com".into(),
            imap: None,
            pop3: None,
            smtp: None,
            signature: None,
            sync_exclude_folders: vec![],
            folder_prefix: None,
        };
        let msg = s
            .to_message(&acc, &Store::new(std::env::temp_dir()))
            .unwrap();
        let raw = rustbird_mime::build_message(&msg);
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("hidden@example.com"));
        assert!(text.contains("Subject: Hi"));
    }

    #[test]
    fn custom_from_validates_and_builds_from_header() {
        let acc = Account {
            id: "me".into(),
            name: "Me".into(),
            email: "me@example.com".into(),
            imap: None,
            pop3: None,
            smtp: None,
            signature: None,
            sync_exclude_folders: vec![],
            folder_prefix: None,
        };
        let store = Store::new(std::env::temp_dir());
        let mut s = ComposeState::new("me".into());
        s.to = "alice@example.com".into();
        s.from_custom = true;
        s.custom_from = "not-an-address".into();
        assert!(s.custom_from_error().is_some());
        assert_eq!(s.to_message(&acc, &store).unwrap_err(), CUSTOM_FROM_INVALID);

        s.custom_from = "Custom Name <custom@example.com>".into();
        assert!(s.custom_from_error().is_none());
        let msg = s.to_message(&acc, &store).unwrap();
        assert_eq!(msg.from.name.as_deref(), Some("Custom Name"));
        assert_eq!(msg.from.email, "custom@example.com");
        let raw = rustbird_mime::build_message(&msg);
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("From: Custom Name <custom@example.com>"), "{text}");
        // The selected account still signs the message.
        assert_eq!(msg.message_id.as_deref().is_some(), true);

        s.custom_from = "Other <other@example.com>, extra@example.com".into();
        assert!(s.custom_from_error().is_some());
        s.from_custom = false;
        assert!(s.custom_from_error().is_none());
        let msg = s.to_message(&acc, &store).unwrap();
        assert_eq!(msg.from.email, "me@example.com");
    }

    #[test]
    fn recipient_validation_formats_and_rejects_bad_input() {
        let a = parse_recipient("Alice <alice@example.com>").unwrap();
        assert_eq!(a.name.as_deref(), Some("Alice"));
        assert_eq!(a.email, "alice@example.com");
        let plain = parse_recipient("bob@example.com").unwrap();
        assert_eq!(plain.to_string(), "bob@example.com");
        assert!(parse_recipient("not-an-email").is_err());
        assert!(parse_recipient("alice@example.com trailing").is_err());
        assert!(parse_recipient("a@b@c").is_err());
        let many = parse_recipient_list("a@x.com, Bob <b@y.com>; c@z.com").unwrap();
        assert_eq!(many.len(), 3);
        assert_eq!(many[1].to_string(), "Bob <b@y.com>");
        assert!(parse_recipient_list(", ; ").is_err());
    }

    #[test]
    fn body_formatting_round_trips_and_builds_html() {
        let (out, sel) = apply_body_format("hello world", 0..5, BodyFormat::Bold);
        assert_eq!(out, "**hello** world");
        assert_eq!(sel, 2..7);
        let (out, _) = apply_body_format(&out, 2..7, BodyFormat::Bold);
        assert_eq!(out, "hello world");

        let (out, _) = apply_body_format("one\ntwo", 0..7, BodyFormat::BulletList);
        assert_eq!(out, "- one\n- two");
        let (out, _) = apply_body_format(&out, 0..10, BodyFormat::BulletList);
        assert_eq!(out, "one\ntwo");
        let (out, _) = apply_body_format("one\ntwo", 0..7, BodyFormat::NumberedList);
        assert_eq!(out, "1. one\n2. two");
        let (out, _) = apply_body_format("hi", 0..2, BodyFormat::Italic);
        assert_eq!(out, "*hi*");

        let body = "**Bold** and *italic* with __underline__ and ~~strike~~\n\n- one\n- two\n\n> quoted";
        let html = body_to_html(body);
        assert!(html.contains("<strong>Bold</strong>"), "{html}");
        assert!(html.contains("<em>italic</em>"), "{html}");
        assert!(html.contains("<u>underline</u>"), "{html}");
        assert!(html.contains("<s>strike</s>"), "{html}");
        assert!(html.contains("<ul><li>one</li><li>two</li></ul>"), "{html}");
        assert!(html.contains("<blockquote><p>quoted</p></blockquote>"), "{html}");
        let plain = body_to_plain(body);
        assert!(plain.contains("Bold and italic with underline and strike"), "{plain}");
        assert!(plain.contains("> quoted"), "{plain}");
    }

    #[test]
    fn formatted_body_builds_html_and_plain_parts() {
        let acc = Account {
            id: "me".into(),
            name: "Me".into(),
            email: "me@example.com".into(),
            imap: None,
            pop3: None,
            smtp: None,
            signature: Some("Me".into()),
            sync_exclude_folders: vec![],
            folder_prefix: None,
        };
        let store = Store::new(std::env::temp_dir());
        let mut s = ComposeState::new("me".into());
        s.to = "alice@example.com".into();
        s.subject = "Formatted".into();
        s.body = "Hello **Alice**\n\n- one\n- two".into();
        let msg = s.to_message(&acc, &store).unwrap();
        assert!(msg.text_body.contains("Hello Alice"), "{}", msg.text_body);
        assert!(!msg.text_body.contains("**"), "{}", msg.text_body);
        assert!(msg.text_body.contains("- one"), "{}", msg.text_body);
        let html = msg.html_body.as_deref().unwrap();
        assert!(html.contains("<strong>Alice</strong>"), "{html}");
        assert!(html.contains("<ul><li>one</li><li>two</li></ul>"), "{html}");
        let raw = rustbird_mime::build_message(&msg);
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("multipart/alternative"), "{text}");
        assert!(text.contains("text/plain"), "{text}");
        assert!(text.contains("text/html"), "{text}");
    }
}
