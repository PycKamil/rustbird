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
    let email = a.email.trim();
    let Some((local, domain)) = email.split_once('@') else {
        return Err(CUSTOM_FROM_INVALID.into());
    };
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || email.chars().any(|c| c.is_whitespace())
        || email.starts_with('.')
        || email.ends_with('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
    {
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
        Ok(ComposeMessage {
            from,
            to,
            cc,
            bcc,
            subject: self.subject.clone(),
            text_body: self.body.clone(),
            html_body: None,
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
}
