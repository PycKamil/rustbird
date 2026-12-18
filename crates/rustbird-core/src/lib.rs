// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's mailnews/base/ (and the
// mailnews/search and mailnews/addrbook sections below) (MPL-2.0);
// see NOTICE.

//! rustbird-core: domain model shared by all Rustbird crates.
//!
//! Thunderbird equivalent: `mailnews/base/` (nsIMsgAccount/nsIMsgFolder/
//! nsIMsgDBHdr concepts) reduced to plain serde types. No Gecko/XPCOM.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

pub mod filters;
pub mod secure;
pub mod spam;
pub mod tags;
pub mod threads;
pub use spam::{junk_filter_enabled, sender_whitelisted, SpamFilter};
pub use tags::{TagDef, TagSet};

// ---------------------------------------------------------------- dates

/// Days since 1970-01-01 for a proleptic-Gregorian civil date.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400; // [0,399]
    let mp = ((m + 9) % 12) as i64; // Mar=0 .. Feb=11
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Inverse of [`days_from_civil`]: (year, month, day).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097; // [0,146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn weekday_from_days(days: i64) -> usize {
    // 1970-01-01 was a Thursday. 0=Sunday.
    (((days + 4) % 7) + 7) as usize % 7
}

/// Parse `YYYY-MM-DD` (search before:/after:) to unix seconds at 00:00 UTC.
pub fn parse_ymd(s: &str) -> Option<i64> {
    let mut it = s.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let d: u32 = it.next()?.parse().ok()?;
    if it.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d) * 86400)
}

// ---------------------------------------------------------------- addresses

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailAddress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub email: String,
}

impl MailAddress {
    pub fn plain(email: impl Into<String>) -> Self {
        Self {
            name: None,
            email: email.into(),
        }
    }
    pub fn named(name: impl Into<String>, email: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            email: email.into(),
        }
    }
}

impl fmt::Display for MailAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.name {
            Some(n) if !n.is_empty() => write!(f, "{} <{}>", n, self.email),
            _ => write!(f, "{}", self.email),
        }
    }
}

/// Comma-join a display list (inverse of mime::parse_address_list consumers).
pub fn format_addresses(addrs: &[MailAddress]) -> String {
    addrs
        .iter()
        .map(|a| a.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------- flags

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Flags(pub u32);

impl Flags {
    pub const SEEN: Flags = Flags(1 << 0);
    pub const ANSWERED: Flags = Flags(1 << 1);
    pub const FLAGGED: Flags = Flags(1 << 2);
    pub const DELETED: Flags = Flags(1 << 3);
    pub const DRAFT: Flags = Flags(1 << 4);

    pub fn contains(self, other: Flags) -> bool {
        self.0 & other.0 == other.0 && other.0 != 0
    }
    pub fn insert(&mut self, f: Flags) {
        self.0 |= f.0;
    }
    pub fn remove(&mut self, f: Flags) {
        self.0 &= !f.0;
    }
    pub fn toggle(&mut self, f: Flags) {
        self.0 ^= f.0;
    }
    pub fn is_unread(self) -> bool {
        !self.contains(Flags::SEEN)
    }

    /// Maildir info letters: D=Draft F=Flagged R=Answered(Reply) S=Seen T=Trashed.
    pub fn to_maildir(self) -> String {
        let mut s = String::new();
        if self.contains(Flags::DRAFT) {
            s.push('D');
        }
        if self.contains(Flags::FLAGGED) {
            s.push('F');
        }
        if self.contains(Flags::ANSWERED) {
            s.push('R');
        }
        if self.contains(Flags::SEEN) {
            s.push('S');
        }
        if self.contains(Flags::DELETED) {
            s.push('T');
        }
        s
    }
    pub fn from_maildir(s: &str) -> Flags {
        let mut f = Flags::default();
        for c in s.chars() {
            match c {
                'D' => f.insert(Flags::DRAFT),
                'F' => f.insert(Flags::FLAGGED),
                'R' => f.insert(Flags::ANSWERED),
                'S' => f.insert(Flags::SEEN),
                'T' => f.insert(Flags::DELETED),
                _ => {}
            }
        }
        f
    }
    /// IMAP flag names.
    pub fn to_imap(self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.contains(Flags::SEEN) {
            v.push("\\Seen");
        }
        if self.contains(Flags::ANSWERED) {
            v.push("\\Answered");
        }
        if self.contains(Flags::FLAGGED) {
            v.push("\\Flagged");
        }
        if self.contains(Flags::DELETED) {
            v.push("\\Deleted");
        }
        if self.contains(Flags::DRAFT) {
            v.push("\\Draft");
        }
        v
    }
    pub fn from_imap(names: &[&str]) -> Flags {
        let mut f = Flags::default();
        for n in names {
            match n.to_ascii_uppercase().as_str() {
                "\\SEEN" => f.insert(Flags::SEEN),
                "\\ANSWERED" => f.insert(Flags::ANSWERED),
                "\\FLAGGED" => f.insert(Flags::FLAGGED),
                "\\DELETED" => f.insert(Flags::DELETED),
                "\\DRAFT" => f.insert(Flags::DRAFT),
                _ => {}
            }
        }
        f
    }
}

impl std::ops::BitOr for Flags {
    type Output = Flags;
    fn bitor(self, rhs: Flags) -> Flags {
        Flags(self.0 | rhs.0)
    }
}

// ---------------------------------------------------------------- folders

pub const FOLDER_INBOX: &str = "Inbox";
pub const FOLDER_SENT: &str = "Sent";
pub const FOLDER_DRAFTS: &str = "Drafts";
pub const FOLDER_TRASH: &str = "Trash";
pub const FOLDER_ARCHIVE: &str = "Archive";
pub const FOLDER_JUNK: &str = "Junk";
pub const FOLDER_OUTBOX: &str = "Outbox";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecialFolder {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Archive,
    Junk,
    Outbox,
}

/// Recognise Thunderbird/IMAP special-folder spellings, case-insensitively.
pub fn special_folder(name: &str) -> Option<SpecialFolder> {
    let n = name.trim().to_lowercase();
    let leaf = n.rsplit('/').next().unwrap_or(&n);
    Some(match leaf {
        "inbox"
        | "caixa de entrada"
        | "entrada"
        | "boîte de réception"
        | "posteingang"
        | "posta in arrivo" => SpecialFolder::Inbox,
        "sent" | "sent items" | "sent mail" | "sent messages" | "correio enviado" | "enviados"
        | "elementos enviados" | "messages envoyés" | "gesendet" | "posta inviata"
        | "verzonden" => SpecialFolder::Sent,
        "drafts" | "draft" | "rascunhos" | "rascunho" | "borradores" | "brouillons"
        | "entwürfe" | "bozze" | "concepten" => SpecialFolder::Drafts,
        "trash"
        | "deleted"
        | "deleted messages"
        | "deleted items"
        | "bin"
        | "caixote do lixo"
        | "lixo"
        | "eliminados"
        | "papelera"
        | "corbeille"
        | "éléments supprimés"
        | "papierkorb"
        | "gelöschte elemente"
        | "cestino"
        | "prullenbak" => SpecialFolder::Trash,
        "archive" | "archives" | "arquivo" | "arquivados" | "archivo" | "archivés" | "archiv"
        | "archivio" | "archief" => SpecialFolder::Archive,
        "junk" | "spam" | "correio não solicitado" | "indésirables" | "spamverdacht" => {
            SpecialFolder::Junk
        }
        "outbox"
        | "unsent messages"
        | "caixa de saída"
        | "mensagens não enviadas"
        | "bandeja de salida"
        | "boîte d'envoi"
        | "postausgang"
        | "posta in uscita" => SpecialFolder::Outbox,
        _ => return None,
    })
}

// ---------------------------------------------------------------- messages

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub filename: Option<String>,
    pub content_type: String,
    pub data: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_id: Option<String>,
    /// Decoded byte length. Set when `data` is not held in memory
    /// (lazy parse from the store), where `data` is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoded_size: Option<u64>,
    /// Index of this attachment among the source message's attachments,
    /// for on-demand decoding from the stored raw message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_index: Option<usize>,
}

impl Attachment {
    /// Decoded size without requiring `data` to be present.
    pub fn size(&self) -> u64 {
        self.decoded_size.unwrap_or(self.data.len() as u64)
    }
    /// True when bytes were deliberately not decoded/held (lazy parse);
    /// resolve via the store (`read_attachment`) before use.
    pub fn is_lazy(&self) -> bool {
        self.part_index.is_some() && self.decoded_size.is_some() && self.data.is_empty()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Message {
    /// Maildir key (unique within folder) once stored; Message-ID otherwise.
    pub id: String,
    pub folder: String,
    #[serde(default)]
    pub flags: Flags,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_date: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default)]
    pub from: Vec<MailAddress>,
    #[serde(default)]
    pub to: Vec<MailAddress>,
    #[serde(default)]
    pub cc: Vec<MailAddress>,
    #[serde(default)]
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<i64>,
    #[serde(default)]
    pub text_body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_body: Option<String>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    /// Original unfolded headers, original key casing preserved.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// Tag keywords (see [`tags`]); filled in by the store.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

impl Message {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    pub fn is_unread(&self) -> bool {
        self.flags.is_unread()
    }
    pub fn effective_date(&self) -> i64 {
        self.date.or(self.internal_date).unwrap_or(0)
    }
    pub fn meta(&self) -> MessageMeta {
        MessageMeta {
            id: self.id.clone(),
            folder: std::sync::Arc::from(self.folder.as_str()),
            flags: self.flags,
            size: self.size,
            internal_date: self.internal_date,
            message_id: self.message_id.clone(),
            from: format_addresses(&self.from),
            to: format_addresses(&self.to),
            subject: self.subject.clone(),
            date: self.date,
            has_attachments: !self.attachments.is_empty(),
            tags: self.tags.clone(),
            references: threads::thread_references(
                self.header("References"),
                self.header("In-Reply-To"),
            ),
        }
    }
}

/// Lightweight listing row (Thunderbird: nsIMsgDBHdr).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MessageMeta {
    pub id: String,
    /// Shared so listing a folder does not copy the folder name per row.
    pub folder: std::sync::Arc<str>,
    #[serde(default)]
    pub flags: Flags,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_date: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub from: String,
    pub to: String,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<i64>,
    pub has_attachments: bool,
    /// Tag keywords (see [`tags`]); filled in by the store.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Ancestor message-ids (no angle brackets), oldest first, parent
    /// last: `References:` plus `In-Reply-To:`. Used for threading.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<String>,
}

impl MessageMeta {
    pub fn is_unread(&self) -> bool {
        self.flags.is_unread()
    }
    pub fn effective_date(&self) -> i64 {
        self.date.or(self.internal_date).unwrap_or(0)
    }
    pub fn has_tag(&self, key: &str) -> bool {
        self.tags.iter().any(|t| t.eq_ignore_ascii_case(key))
    }
    /// One-line sender label for listings: display name if present.
    pub fn sender_label(&self) -> &str {
        if self.from.is_empty() {
            &self.to
        } else {
            &self.from
        }
    }
}

/// Outgoing message (Thunderbird: msgCompose). Bcc is envelope-only.
#[derive(Clone, Debug, Default)]
pub struct ComposeMessage {
    pub from: MailAddress,
    pub to: Vec<MailAddress>,
    pub cc: Vec<MailAddress>,
    pub bcc: Vec<MailAddress>,
    pub subject: String,
    pub text_body: String,
    pub html_body: Option<String>,
    pub attachments: Vec<Attachment>,
    pub date: Option<i64>,
    pub message_id: Option<String>,
    /// Parent message-id (without brackets) for `In-Reply-To:`.
    pub in_reply_to: Option<String>,
    /// Ancestor message-ids (without brackets) for `References:`,
    /// oldest first, parent last.
    pub references: Vec<String>,
    /// Account signature appended at build time (after `-- ` separator).
    pub signature: Option<String>,
}

// ---------------------------------------------------------------- accounts / profile

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Security {
    #[default]
    Plain,
    #[serde(rename = "starttls")]
    StartTls,
    Tls,
}

impl Security {
    pub fn parse(s: &str) -> Option<Security> {
        Some(match s.to_ascii_lowercase().as_str() {
            "plain" => Security::Plain,
            "starttls" => Security::StartTls,
            "tls" | "ssl" | "ssl/tls" => Security::Tls,
            _ => return None,
        })
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Security::Plain => "plain",
            Security::StartTls => "starttls",
            Security::Tls => "tls",
        }
    }
}

/// OAuth2 (XOAUTH2) settings for a server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthConfig {
    /// Identity provider issuing the tokens. Absent in older configs,
    /// which were all Google.
    #[serde(default, skip_serializing_if = "OAuthProvider::is_google")]
    pub provider: OAuthProvider,
    pub client_id: String,
    /// Env var holding the client secret. Empty = public client (no
    /// secret; the norm for Microsoft desktop apps).
    #[serde(default)]
    pub client_secret_env: String,
}

/// OAuth2 identity providers Rustbird can sign in with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OAuthProvider {
    /// Gmail / Google Workspace.
    #[default]
    Google,
    /// Microsoft 365 / Outlook.com (Entra ID v2 endpoint).
    Microsoft,
}

impl OAuthProvider {
    pub fn is_google(&self) -> bool {
        *self == OAuthProvider::Google
    }
    /// Human-readable name for UI and messages.
    pub fn label(self) -> &'static str {
        match self {
            OAuthProvider::Google => "Google",
            OAuthProvider::Microsoft => "Microsoft",
        }
    }
    pub fn parse(s: &str) -> Option<OAuthProvider> {
        match s.trim().to_ascii_lowercase().as_str() {
            "google" | "gmail" => Some(OAuthProvider::Google),
            "microsoft" | "ms" | "outlook" | "office365" | "o365" | "m365" => {
                Some(OAuthProvider::Microsoft)
            }
            _ => None,
        }
    }
    /// Guess the provider from a server host name (Microsoft hosted
    /// IMAP/POP/SMTP hosts), defaulting to Google.
    pub fn for_host(host: &str) -> OAuthProvider {
        let h = host.trim().to_ascii_lowercase();
        if h.ends_with("office365.com") || h.ends_with("outlook.com") || h.ends_with("office.com") {
            OAuthProvider::Microsoft
        } else {
            OAuthProvider::Google
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub security: Security,
    pub username: String,
    /// Name of env var holding the password. Passwords are never written to
    /// accounts.json (Thunderbird stores them in the OS login manager).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    /// Keychain item account name (service `rustbird`) holding the
    /// password in the OS login manager (macOS Keychain via the
    /// `security` tool, Secret Service on Linux, Credential Manager on
    /// Windows). Resolution order: env var, then keychain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_keychain: Option<String>,
    /// When set, authenticate with XOAUTH2 bearer tokens instead of the
    /// password above (Gmail/Google Workspace).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<OAuthConfig>,
}

impl ServerConfig {
    pub fn password(&self) -> Option<String> {
        if let Some(k) = &self.password_env {
            if let Ok(v) = std::env::var(k) {
                return Some(v);
            }
        }
        self.password_keychain.as_deref().and_then(keychain_get)
    }
    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// Keychain service name for all Rustbird login items.
const KEYCHAIN_SERVICE: &str = "rustbird";

#[cfg(target_os = "macos")]
fn security_bin() -> String {
    std::env::var("RUSTBIRD_SECURITY_BIN").unwrap_or_else(|_| "/usr/bin/security".to_string())
}

/// Read a password from the OS login manager: the macOS login keychain
/// (`security find-generic-password -a <account> -s rustbird -w`), the
/// Secret Service on Linux, Credential Manager on Windows.
/// `None` on other platforms, missing items, or any failure.
fn keychain_get(account: &str) -> Option<String> {
    #[cfg(any(target_os = "linux", windows))]
    {
        keyring::Entry::new(KEYCHAIN_SERVICE, account)
            .and_then(|e| e.get_password())
            .ok()
            .filter(|s| !s.is_empty())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = account;
        None
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new(security_bin())
            .args([
                "find-generic-password",
                "-a",
                account,
                "-s",
                KEYCHAIN_SERVICE,
                "-w",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).into_owned();
        let s = s.trim_end_matches(['\r', '\n']);
        if s.is_empty() {
            None
        } else {
            Some(s.to_string())
        }
    }
}

/// Store (or update) a password in the OS login manager (see
/// [`keychain_get`]). Errors on platforms without one.
pub fn keychain_set(account: &str, password: &str) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", windows))]
    {
        keyring::Entry::new(KEYCHAIN_SERVICE, account)
            .and_then(|e| e.set_password(password))
            .map_err(|e| std::io::Error::other(format!("keyring store failed: {}", e)))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (account, password);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no OS password store on this platform",
        ))
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new(security_bin())
            .args([
                "add-generic-password",
                "-a",
                account,
                "-s",
                KEYCHAIN_SERVICE,
                "-w",
                password,
                "-U",
            ])
            .output()?;
        if out.status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "security add-generic-password failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imap: Option<ServerConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pop3: Option<ServerConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp: Option<ServerConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Remote folder names/patterns skipped during sync (e.g.
    /// `[Gmail]/All Mail`). Matching is case-insensitive against the full
    /// remote name or its leaf; a trailing `*` makes it a prefix pattern.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sync_exclude_folders: Vec<String>,
    /// Local folder namespace for this account (the first path segment of
    /// its folders, e.g. `imap_gmail_com`). Migrated Thunderbird accounts
    /// carry the exact ImapMail directory name; other accounts get a stable
    /// id-derived prefix. Kept stable across account reordering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_prefix: Option<String>,
}

/// Sanitize a folder namespace segment so it cannot collide with the
/// store's `.`-separated folder file names or path separators.
pub fn sanitize_folder_prefix(s: &str) -> String {
    let cleaned: String = s
        .trim()
        .chars()
        .map(|c| match c {
            '.' | '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_whitespace() => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim_matches('_').to_string();
    if cleaned.is_empty() {
        "account".to_string()
    } else {
        cleaned
    }
}

impl Account {
    pub fn identity(&self) -> MailAddress {
        MailAddress {
            name: Some(self.name.clone()),
            email: self.email.clone(),
        }
    }

    /// Stable local folder namespace for this account. Migrated Thunderbird
    /// accounts use their ImapMail directory name; all others derive one
    /// from the account id so reordering accounts never moves folders.
    pub fn folder_prefix(&self) -> String {
        match self.folder_prefix.as_deref() {
            Some(p) if !p.trim().is_empty() => sanitize_folder_prefix(p),
            _ => format!("acc-{}", sanitize_folder_prefix(&self.id)),
        }
    }

    /// Whether a sync run should also download via POP3. POP3 is only
    /// a fallback: when IMAP is configured too (one-click Gmail sets
    /// both), the two protocols deliver the same mailbox through
    /// independent UID maps, so syncing both duplicates every message
    /// in Inbox. Explicit protocol flags (`--pop3`) still win.
    pub fn should_sync_pop3(&self, explicit_imap: bool, explicit_pop3: bool) -> bool {
        self.pop3.is_some() && (explicit_pop3 || (!explicit_imap && self.imap.is_none()))
    }
}

/// Does `remote` (full IMAP folder name) match any exclusion pattern?
/// Patterns match the full name or just the leaf after the last `/`,
/// case-insensitively; a trailing `*` means prefix match.
pub fn folder_excluded(remote: &str, patterns: &[String]) -> bool {
    let leaf = remote.rsplit('/').next().unwrap_or(remote);
    patterns.iter().any(|p| {
        let p = p.trim();
        if p.is_empty() {
            return false;
        }
        match p.strip_suffix('*') {
            Some(prefix) => {
                remote
                    .to_ascii_lowercase()
                    .starts_with(&prefix.to_ascii_lowercase())
                    || leaf
                        .to_ascii_lowercase()
                        .starts_with(&prefix.to_ascii_lowercase())
            }
            None => remote.eq_ignore_ascii_case(p) || leaf.eq_ignore_ascii_case(p),
        }
    })
}

/// Map a remote IMAP folder name to the local nested display name:
/// `A/B/C` stays `A/B/C` (dots inside a segment become `_` so they
/// cannot collide with the Maildir++ `.` separator); a lone `INBOX`
/// (any case) maps to `Inbox`.
pub fn local_folder_for_remote(remote: &str) -> String {
    let segs: Vec<String> = remote
        .split('/')
        .map(|s| s.trim().replace('.', "_"))
        .filter(|s| !s.is_empty())
        .collect();
    if segs.len() == 1 && segs[0].eq_ignore_ascii_case("INBOX") {
        return FOLDER_INBOX.to_string();
    }
    if segs.is_empty() {
        return FOLDER_INBOX.to_string();
    }
    segs.join("/")
}

/// Local folder name for an IMAP remote folder inside an account's own
/// namespace: `<account-prefix>/<remote path>`.
pub fn account_folder_for_remote(account: &Account, remote: &str) -> String {
    format!(
        "{}/{}",
        account.folder_prefix(),
        local_folder_for_remote(remote)
    )
}

/// Local folder name for a special folder inside an account's namespace.
pub fn account_special_folder(account: &Account, special: &str) -> String {
    format!("{}/{}", account.folder_prefix(), special)
}

/// The same special folder within the account namespace that owns `folder`.
/// Global folders (no account prefix) keep the plain special name.
pub fn sibling_special_folder(folder: &str, special: &str) -> String {
    match folder.split_once('/') {
        Some((prefix, _)) if !prefix.is_empty() => format!("{}/{}", prefix, special),
        _ => special.to_string(),
    }
}

/// Strip an account folder prefix from a local folder name, if present.
pub fn strip_account_prefix<'a>(local: &'a str, prefix: &str) -> &'a str {
    let p = format!("{}/", prefix);
    local.strip_prefix(&p).unwrap_or(local)
}

/// Local folder name for each remote IMAP folder of one account, from
/// the server's LIST (`(name, attributes)`). Like Thunderbird, the
/// account's special folders are the local special folders: a remote
/// folder with a special-use attribute (RFC 6154 `\Sent`, `\Drafts`,
/// `\Trash`, `\Junk`, `\Archive`; Gmail sends them) maps to local
/// Sent/Drafts/Trash/Junk/Archive, so `[Gmail]/Sent Mail` is the local
/// Sent folder rather than a second one. Servers without special-use
/// attributes fall back to well-known names (`Sent Items`, `Spam`, …),
/// but only for top-level folders or direct children of INBOX or
/// `[Gmail]`/`[Google Mail]`, and only for roles no attribute claimed.
/// Each role maps at most one remote folder; everything else keeps
/// [`local_folder_for_remote`].
pub fn map_remote_folders(remote: &[(String, String)]) -> Vec<(String, String)> {
    let role_of_attr = |attrs: &str| -> Option<SpecialFolder> {
        let a = attrs.to_ascii_lowercase();
        let has = |t: &str| a.split_whitespace().any(|w| w == t);
        if has("\\sent") {
            Some(SpecialFolder::Sent)
        } else if has("\\drafts") {
            Some(SpecialFolder::Drafts)
        } else if has("\\trash") {
            Some(SpecialFolder::Trash)
        } else if has("\\junk") {
            Some(SpecialFolder::Junk)
        } else if has("\\archive") {
            Some(SpecialFolder::Archive)
        } else {
            None
        }
    };
    let role_by_name = |name: &str| -> Option<SpecialFolder> {
        let segs: Vec<&str> = name.split('/').collect();
        let parent_ok = match segs.as_slice() {
            [_] => true,
            [p, _] => {
                let p = p.to_ascii_lowercase();
                p == "inbox" || p == "[gmail]" || p == "[google mail]"
            }
            _ => false,
        };
        match special_folder(name)? {
            SpecialFolder::Inbox | SpecialFolder::Outbox => None,
            r if parent_ok => Some(r),
            _ => None,
        }
    };
    let local_of = |r: SpecialFolder| match r {
        SpecialFolder::Sent => FOLDER_SENT,
        SpecialFolder::Drafts => FOLDER_DRAFTS,
        SpecialFolder::Trash => FOLDER_TRASH,
        SpecialFolder::Junk => FOLDER_JUNK,
        SpecialFolder::Archive => FOLDER_ARCHIVE,
        SpecialFolder::Inbox => FOLDER_INBOX,
        SpecialFolder::Outbox => FOLDER_OUTBOX,
    };
    let mut claimed: Vec<SpecialFolder> = Vec::new();
    let mut by_attr: Vec<Option<SpecialFolder>> = Vec::with_capacity(remote.len());
    for (_, attrs) in remote {
        let r = role_of_attr(attrs).filter(|r| !claimed.contains(r));
        if let Some(r) = r {
            claimed.push(r);
        }
        by_attr.push(r);
    }
    let roles: Vec<Option<SpecialFolder>> = remote
        .iter()
        .zip(by_attr)
        .map(|((name, _), attr_role)| {
            attr_role.or_else(|| {
                let r = role_by_name(name).filter(|r| !claimed.contains(r))?;
                claimed.push(r);
                Some(r)
            })
        })
        .collect();
    let special_locals: Vec<&str> = claimed.iter().map(|r| local_of(*r)).collect();
    remote
        .iter()
        .zip(roles)
        .map(|((name, _), role)| {
            let local = match role {
                Some(r) => local_of(r).to_string(),
                None => {
                    let l = local_folder_for_remote(name);
                    // A plain folder whose name equals a special folder
                    // another remote folder already fills (a Gmail label
                    // called "Sent") gets its own local folder.
                    if special_locals.iter().any(|s| s.eq_ignore_ascii_case(&l)) {
                        format!("{} (folder)", l)
                    } else {
                        l
                    }
                }
            };
            (name.clone(), local)
        })
        .collect()
}

/// Profile directory resolution: explicit > $RUSTBIRD_HOME > ~/.rustbird.
pub fn resolve_profile_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Ok(p) = std::env::var("RUSTBIRD_HOME") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    // Windows rarely sets HOME: use %APPDATA%\Rustbird (roaming
    // profile data, like Thunderbird's %APPDATA%\Thunderbird).
    #[cfg(windows)]
    if let Some(a) = std::env::var_os("APPDATA").filter(|a| !a.is_empty()) {
        return PathBuf::from(a).join("Rustbird");
    }
    match std::env::var_os("HOME") {
        Some(h) => PathBuf::from(h).join(".rustbird"),
        None => PathBuf::from(".rustbird"),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Profile {
    #[serde(default)]
    pub accounts: Vec<Account>,
}

impl Profile {
    fn accounts_path(dir: &Path) -> PathBuf {
        dir.join("accounts.json")
    }
    pub fn load(dir: &Path) -> Profile {
        let p = Self::accounts_path(dir);
        let mut profile: Profile = match secure::read_profile_bytes(dir, &p) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => Profile::default(),
        };
        if profile.ensure_folder_prefixes() {
            let _ = profile.save(dir);
        }
        profile
    }

    /// Fill missing `folder_prefix` values. Accounts that share a mail host
    /// are numbered in account order (`host`, `host-1`, ...), matching
    /// Thunderbird's ImapMail directory naming for migrated profiles. Once
    /// written, prefixes stay stable across reordering.
    pub fn ensure_folder_prefixes(&mut self) -> bool {
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut changed = false;
        for acc in &mut self.accounts {
            let host = acc
                .imap
                .as_ref()
                .or(acc.pop3.as_ref())
                .map(|s| s.host.trim().to_ascii_lowercase())
                .unwrap_or_default();
            let idx = *counts.entry(host.clone()).or_insert(0);
            *counts.get_mut(&host).unwrap() += 1;
            if acc.folder_prefix.is_none() {
                let dir_host = if host.is_empty() {
                    format!("acc-{}", sanitize_folder_prefix(&acc.id))
                } else if idx == 0 {
                    host.clone()
                } else {
                    match host.rsplit_once('.') {
                        Some((base, tld)) => format!("{}-{}.{}", base, idx, tld),
                        None => format!("{}-{}", host, idx),
                    }
                };
                acc.folder_prefix = Some(sanitize_folder_prefix(&dir_host));
                changed = true;
            }
        }
        changed
    }
    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        secure::write_profile_bytes(
            dir,
            &Self::accounts_path(dir),
            &serde_json::to_vec_pretty(self).unwrap(),
            true,
        )
    }
    pub fn account(&self, id_or_email: &str) -> Option<&Account> {
        self.accounts
            .iter()
            .find(|a| a.id == id_or_email || a.email.eq_ignore_ascii_case(id_or_email))
            .or_else(|| self.accounts.first())
    }
    /// Insert or replace the account matching `acc` by id or email
    /// (case-insensitive), returning the stored id. An existing
    /// account keeps its id: sync state is keyed by id
    /// (`sync/<id>-imap.json`), so a relogin that derives a fresh id
    /// (e.g. from the email local part) would orphan the old map and
    /// re-download the whole mailbox on top of the existing mail.
    pub fn upsert_account(&mut self, mut acc: Account) -> String {
        if let Some(e) = self
            .accounts
            .iter_mut()
            .find(|a| a.id == acc.id || a.email.eq_ignore_ascii_case(&acc.email))
        {
            let id = e.id.clone();
            if acc.folder_prefix.is_none() {
                acc.folder_prefix = e.folder_prefix.clone();
            }
            *e = acc;
            e.id = id.clone();
            id
        } else {
            let id = acc.id.clone();
            if acc.folder_prefix.is_none() {
                let base = format!("acc-{}", sanitize_folder_prefix(&acc.id));
                let mut cand = base.clone();
                let mut n = 2;
                while self.accounts.iter().any(|a| a.folder_prefix() == cand) {
                    cand = format!("{}-{}", base, n);
                    n += 1;
                }
                acc.folder_prefix = Some(cand);
            }
            self.accounts.push(acc);
            id
        }
    }
}

/// Write via a unique temp file + atomic rename so a crash or concurrent
/// writer cannot truncate the destination.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp = path.with_file_name(format!(".{}.{}.tmp", name, std::process::id()));
    let res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

// ---------------------------------------------------------------- search
// Thunderbird equivalent: mailnews/search (nsMsgSearchTerm) simplified to
// whitespace-AND terms with field prefixes.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchTerm {
    Text(String),
    From(String),
    To(String),
    Subject(String),
    Before(i64),
    After(i64),
    HasAttachment,
    Unread,
    Read,
    Flagged,
    Deleted,
    /// Case-insensitive regular expression over subject/from/to/body.
    Regex(String),
    FromRegex(String),
    ToRegex(String),
    SubjectRegex(String),
    /// `tag:NAME` — a tag keyword (or, before [`SearchQuery::resolve_tags`],
    /// a display name).
    Tag(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchQuery {
    pub terms: Vec<SearchTerm>,
}

fn split_terms(q: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    for c in q.chars() {
        match c {
            '"' => in_q = !in_q,
            c if c.is_whitespace() && !in_q => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Case-insensitive substring test with no allocation on the ASCII fast
/// path (the overwhelmingly common case for headers/bodies). Non-ASCII
/// input falls back to full Unicode lowercasing of both sides.
fn contains_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        return h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
    }
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

fn addr_contains(addrs: &[MailAddress], needle: &str) -> bool {
    addrs.iter().any(|a| {
        contains_ci(&a.email, needle) || a.name.as_deref().is_some_and(|n| contains_ci(n, needle))
    })
}

/// Case-insensitive regex match; an invalid pattern simply matches nothing.
fn regex_match(pattern: &str, text: &str) -> bool {
    regex::RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .map(|re| re.is_match(text))
        .unwrap_or(false)
}

fn addr_contains_regex(addrs: &[MailAddress], pattern: &str) -> bool {
    addrs.iter().any(|a| {
        regex_match(pattern, &a.email) || a.name.as_deref().is_some_and(|n| regex_match(pattern, n))
    })
}

/// Parse a regex term value: `/pattern/` or `regex:pattern`.
fn parse_regex_value(v: &str) -> Option<String> {
    if v.len() >= 2 && v.starts_with('/') && v.ends_with('/') {
        return Some(v[1..v.len() - 1].to_string());
    }
    // Use get() rather than slicing at a fixed byte offset: a user search
    // like "hello\u{e7}" has more than six bytes, but byte 6 falls inside
    // the two-byte character and would panic. Non-regex words simply fall
    // through to a plain text term.
    if let Some(rest) = v.get(..6) {
        if rest.eq_ignore_ascii_case("regex:") {
            return Some(v[6..].to_string());
        }
    }
    None
}

impl SearchQuery {
    pub fn parse(q: &str) -> SearchQuery {
        let mut terms = Vec::new();
        for t in split_terms(q) {
            let lower = t.to_ascii_lowercase();
            if let Some(v) = lower.strip_prefix("from:") {
                let orig = &t[5..];
                if let Some(re) = parse_regex_value(orig) {
                    terms.push(SearchTerm::FromRegex(re));
                } else {
                    terms.push(SearchTerm::From(v.to_string()));
                }
            } else if let Some(v) = lower.strip_prefix("to:") {
                let orig = &t[3..];
                if let Some(re) = parse_regex_value(orig) {
                    terms.push(SearchTerm::ToRegex(re));
                } else {
                    terms.push(SearchTerm::To(v.to_string()));
                }
            } else if let Some(v) = lower.strip_prefix("subject:") {
                let orig = &t[8..];
                if let Some(re) = parse_regex_value(orig) {
                    terms.push(SearchTerm::SubjectRegex(re));
                } else {
                    terms.push(SearchTerm::Subject(v.to_string()));
                }
            } else if let Some(v) = lower.strip_prefix("before:") {
                match parse_ymd(v) {
                    Some(ts) => terms.push(SearchTerm::Before(ts)),
                    None => terms.push(SearchTerm::Text(t)),
                }
            } else if let Some(v) = lower.strip_prefix("after:") {
                match parse_ymd(v) {
                    Some(ts) => terms.push(SearchTerm::After(ts)),
                    None => terms.push(SearchTerm::Text(t)),
                }
            } else if lower == "has:attachment" {
                terms.push(SearchTerm::HasAttachment);
            } else if lower == "is:unread" {
                terms.push(SearchTerm::Unread);
            } else if lower == "is:read" {
                terms.push(SearchTerm::Read);
            } else if lower == "is:flagged" {
                terms.push(SearchTerm::Flagged);
            } else if lower == "is:deleted" {
                terms.push(SearchTerm::Deleted);
            } else if lower.starts_with("tag:") && t.len() > 4 {
                terms.push(SearchTerm::Tag(t[4..].to_string()));
            } else if let Some(re) = parse_regex_value(&t) {
                terms.push(SearchTerm::Regex(re));
            } else {
                terms.push(SearchTerm::Text(t));
            }
        }
        SearchQuery { terms }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// Map `tag:` display names (`tag:"to do"`) to their keywords.
    pub fn resolve_tags(mut self, defs: &TagSet) -> SearchQuery {
        for t in &mut self.terms {
            if let SearchTerm::Tag(v) = t {
                *v = defs.resolve(v);
            }
        }
        self
    }

    /// True when deciding a match requires the body or real attachment
    /// detection (both unavailable from header-only metadata).
    pub fn needs_body(&self) -> bool {
        self.terms.iter().any(|t| {
            matches!(
                t,
                SearchTerm::Text(_) | SearchTerm::HasAttachment | SearchTerm::Regex(_)
            )
        })
    }

    /// Header-decidable terms only: `Text` and `HasAttachment` terms are
    /// deferred (treated as matching) so callers can cheap-reject before
    /// parsing bodies. False here means the message cannot match.
    pub fn matches_meta_lenient(&self, m: &MessageMeta) -> bool {
        self.terms.iter().all(|t| match t {
            SearchTerm::Text(_) | SearchTerm::HasAttachment | SearchTerm::Regex(_) => true,
            SearchTerm::From(s) => contains_ci(&m.from, s),
            SearchTerm::To(s) => contains_ci(&m.to, s),
            SearchTerm::Subject(s) => contains_ci(&m.subject, s),
            SearchTerm::FromRegex(p) => regex_match(p, &m.from),
            SearchTerm::ToRegex(p) => regex_match(p, &m.to),
            SearchTerm::SubjectRegex(p) => regex_match(p, &m.subject),
            SearchTerm::Before(ts) => m.effective_date() < *ts,
            SearchTerm::After(ts) => m.effective_date() >= *ts,
            SearchTerm::Unread => m.flags.is_unread(),
            SearchTerm::Read => !m.flags.is_unread(),
            SearchTerm::Flagged => m.flags.contains(Flags::FLAGGED),
            SearchTerm::Deleted => m.flags.contains(Flags::DELETED),
            SearchTerm::Tag(k) => m.tags.iter().any(|t| t.eq_ignore_ascii_case(k)),
        })
    }

    pub fn matches_message(&self, m: &Message) -> bool {
        self.terms.iter().all(|t| match t {
            SearchTerm::Text(s) => {
                contains_ci(&m.subject, s)
                    || addr_contains(&m.from, s)
                    || addr_contains(&m.to, s)
                    || contains_ci(&m.text_body, s)
            }
            SearchTerm::From(s) => addr_contains(&m.from, s),
            SearchTerm::To(s) => addr_contains(&m.to, s) || addr_contains(&m.cc, s),
            SearchTerm::Subject(s) => contains_ci(&m.subject, s),
            SearchTerm::Regex(p) => {
                regex_match(p, &m.subject)
                    || addr_contains_regex(&m.from, p)
                    || addr_contains_regex(&m.to, p)
                    || regex_match(p, &m.text_body)
            }
            SearchTerm::FromRegex(p) => addr_contains_regex(&m.from, p),
            SearchTerm::ToRegex(p) => {
                addr_contains_regex(&m.to, p) || addr_contains_regex(&m.cc, p)
            }
            SearchTerm::SubjectRegex(p) => regex_match(p, &m.subject),
            SearchTerm::Before(ts) => m.effective_date() < *ts,
            SearchTerm::After(ts) => m.effective_date() >= *ts,
            SearchTerm::HasAttachment => !m.attachments.is_empty(),
            SearchTerm::Unread => m.flags.is_unread(),
            SearchTerm::Read => !m.flags.is_unread(),
            SearchTerm::Flagged => m.flags.contains(Flags::FLAGGED),
            SearchTerm::Deleted => m.flags.contains(Flags::DELETED),
            SearchTerm::Tag(k) => m.tags.iter().any(|t| t.eq_ignore_ascii_case(k)),
        })
    }

    /// Listing-level match (subject/address/date/flags only; no body scan).
    pub fn matches_meta(&self, m: &MessageMeta) -> bool {
        self.terms.iter().all(|t| match t {
            SearchTerm::Text(s) => {
                contains_ci(&m.subject, s) || contains_ci(&m.from, s) || contains_ci(&m.to, s)
            }
            SearchTerm::From(s) => contains_ci(&m.from, s),
            SearchTerm::To(s) => contains_ci(&m.to, s),
            SearchTerm::Subject(s) => contains_ci(&m.subject, s),
            SearchTerm::Regex(p) => {
                regex_match(p, &m.subject) || regex_match(p, &m.from) || regex_match(p, &m.to)
            }
            SearchTerm::FromRegex(p) => regex_match(p, &m.from),
            SearchTerm::ToRegex(p) => regex_match(p, &m.to),
            SearchTerm::SubjectRegex(p) => regex_match(p, &m.subject),
            SearchTerm::Before(ts) => m.effective_date() < *ts,
            SearchTerm::After(ts) => m.effective_date() >= *ts,
            SearchTerm::HasAttachment => m.has_attachments,
            SearchTerm::Unread => m.flags.is_unread(),
            SearchTerm::Read => !m.flags.is_unread(),
            SearchTerm::Flagged => m.flags.contains(Flags::FLAGGED),
            SearchTerm::Deleted => m.flags.contains(Flags::DELETED),
            SearchTerm::Tag(k) => m.tags.iter().any(|t| t.eq_ignore_ascii_case(k)),
        })
    }
}

// ---------------------------------------------------------------- Thunderbird profile discovery

/// Locate Thunderbird profile directories containing `Mail`, `ImapMail`,
/// or `prefs.js` (accounts/signatures live beside `prefs.js`).
/// Honors `RUSTBIRD_THUNDERBIRD_DIR` (profile dir or Thunderbird data root).
pub fn discover_thunderbird_profile_dirs() -> Vec<PathBuf> {
    let mut bases: Vec<PathBuf> = Vec::new();
    if let Some(p) = std::env::var_os("RUSTBIRD_THUNDERBIRD_DIR") {
        if !p.is_empty() {
            bases.push(PathBuf::from(p));
        }
    } else if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            bases.push(PathBuf::from(appdata).join("Thunderbird"));
        }
        if let Some(home) = std::env::var_os("USERPROFILE") {
            bases.push(
                PathBuf::from(home)
                    .join("AppData")
                    .join("Roaming")
                    .join("Thunderbird"),
            );
        }
    } else if cfg!(target_os = "macos") {
        if let Some(home) = std::env::var_os("HOME") {
            bases.push(PathBuf::from(home).join("Library").join("Thunderbird"));
        }
    } else {
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            bases.push(home.join(".thunderbird"));
            bases.push(home.join("snap/thunderbird/common/.thunderbird"));
        }
    }
    fn collect_profiles(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if !dir.is_dir() {
            return;
        }
        if dir.join("Mail").is_dir()
            || dir.join("ImapMail").is_dir()
            || dir.join("prefs.js").is_file()
        {
            out.push(dir.to_path_buf());
            return;
        }
        if depth == 0 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in rd.filter_map(|e| e.ok()) {
            let p = entry.path();
            if p.is_dir() {
                collect_profiles(&p, depth - 1, out);
            }
        }
    }
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for base in bases {
        let mut found = Vec::new();
        collect_profiles(&base, 2, &mut found);
        for p in found {
            let key = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
            if seen.insert(key) {
                out.push(p);
            }
        }
    }
    out
}

// ---------------------------------------------------------------- address book
// Thunderbird equivalent: mailnews/addrbook (nsIAbCard), vCard 3.0/4.0 I/O.

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub emails: Vec<String>,
    #[serde(default)]
    pub phones: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AddressBook {
    #[serde(default)]
    pub contacts: Vec<Contact>,
}

fn vcard_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') | Some('N') => out.push('\n'),
                Some(x) => out.push(x),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn vcard_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace(',', "\\,")
        .replace(';', "\\;")
}

impl AddressBook {
    pub fn load(dir: &Path) -> AddressBook {
        match secure::read_profile_bytes(dir, &dir.join("addressbook.json")) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
            Err(_) => AddressBook::default(),
        }
    }
    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        secure::write_profile_bytes(
            dir,
            &dir.join("addressbook.json"),
            &serde_json::to_vec_pretty(self).unwrap(),
            true,
        )
    }
    /// Insert or merge by case-insensitive email; falls back to name match.
    pub fn upsert(&mut self, mut c: Contact) {
        if c.id.is_empty() {
            c.id = format!(
                "c{}-{}",
                c.emails
                    .first()
                    .cloned()
                    .unwrap_or_else(|| c.name.clone())
                    .to_ascii_lowercase(),
                self.contacts.len()
            );
        }
        let hit = self.contacts.iter_mut().find(|e| {
            (!c.emails.is_empty()
                && e.emails
                    .iter()
                    .any(|x| c.emails.iter().any(|y| x.eq_ignore_ascii_case(y))))
                || e.name.eq_ignore_ascii_case(&c.name)
        });
        match hit {
            Some(e) => {
                if e.name.is_empty() {
                    e.name = c.name;
                }
                for em in c.emails {
                    if !e.emails.contains(&em) {
                        e.emails.push(em);
                    }
                }
                for ph in c.phones {
                    if !e.phones.contains(&ph) {
                        e.phones.push(ph);
                    }
                }
                if e.org.is_none() {
                    e.org = c.org;
                }
                if e.notes.is_none() {
                    e.notes = c.notes;
                }
            }
            None => self.contacts.push(c),
        }
    }
    pub fn search(&self, q: &str) -> Vec<&Contact> {
        let q = q.to_ascii_lowercase();
        self.contacts
            .iter()
            .filter(|c| {
                c.name.to_ascii_lowercase().contains(&q)
                    || c.emails.iter().any(|e| e.to_ascii_lowercase().contains(&q))
                    || c.phones.iter().any(|p| p.contains(&q))
            })
            .collect()
    }
    pub fn to_vcard(&self) -> String {
        let mut out = String::new();
        for c in &self.contacts {
            out.push_str("BEGIN:VCARD\r\nVERSION:4.0\r\n");
            out.push_str(&format!("FN:{}\r\n", vcard_escape(&c.name)));
            for e in &c.emails {
                out.push_str(&format!("EMAIL:{}\r\n", vcard_escape(e)));
            }
            for p in &c.phones {
                out.push_str(&format!("TEL:{}\r\n", vcard_escape(p)));
            }
            if let Some(org) = &c.org {
                out.push_str(&format!("ORG:{}\r\n", vcard_escape(org)));
            }
            if let Some(n) = &c.notes {
                out.push_str(&format!("NOTE:{}\r\n", vcard_escape(n)));
            }
            out.push_str("END:VCARD\r\n");
        }
        out
    }
    pub fn from_vcard(text: &str) -> Vec<Contact> {
        let mut out = Vec::new();
        let mut cur: Option<Contact> = None;
        for raw_line in text.lines() {
            let line = raw_line.trim_end_matches('\r');
            // vCard line folding: continuation starts with space/tab.
            let line = line.strip_prefix([' ', '\t']).map_or(line, |_| line);
            if line.eq_ignore_ascii_case("BEGIN:VCARD") {
                cur = Some(Contact::default());
            } else if line.eq_ignore_ascii_case("END:VCARD") {
                if let Some(mut c) = cur.take() {
                    if c.name.is_empty() && !c.emails.is_empty() {
                        c.name = c.emails[0].clone();
                    }
                    out.push(c);
                }
            } else if let Some(c) = cur.as_mut() {
                let Some((key, val)) = line.split_once(':') else {
                    continue;
                };
                let key = key.split(';').next().unwrap_or(key).to_ascii_uppercase();
                let val = vcard_unescape(val.trim());
                match key.as_str() {
                    "FN" | "N" => {
                        if c.name.is_empty() {
                            c.name = val.replace(';', " ");
                        }
                    }
                    "EMAIL" => c.emails.push(val),
                    "TEL" => c.phones.push(val),
                    "ORG" => c.org = Some(val.split(';').next().unwrap_or("").to_string()),
                    "NOTE" => c.notes = Some(val),
                    _ => {}
                }
            }
        }
        out
    }
}

/// A compose template (Thunderbird message templates): named subject
/// + body applied to a new compose. Stored in `<profile>/templates.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Template {
    pub name: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub body: String,
}

pub fn load_templates(dir: &Path) -> Vec<Template> {
    match secure::read_profile_bytes(dir, &dir.join("templates.json")) {
        Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

pub fn save_templates(dir: &Path, templates: &[Template]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    secure::write_profile_bytes(
        dir,
        &dir.join("templates.json"),
        &serde_json::to_vec_pretty(&templates).unwrap(),
        true,
    )
}

/// A saved search shown as a virtual folder in the folder pane
/// (Thunderbird's "Save Search as Virtual Folder"). Stored in
/// `<profile>/searches.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSearch {
    pub id: String,
    pub name: String,
    pub query: String,
    /// Optional folder scope; `None` searches every folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SavedSearches {
    #[serde(default)]
    pub searches: Vec<SavedSearch>,
}

impl SavedSearches {
    pub fn load(dir: &Path) -> SavedSearches {
        match secure::read_profile_bytes(dir, &dir.join("searches.json")) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
            Err(_) => SavedSearches::default(),
        }
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        secure::write_profile_bytes(
            dir,
            &dir.join("searches.json"),
            &serde_json::to_vec_pretty(self).unwrap(),
            true,
        )
    }

    /// Insert or replace a saved search, assigning an id when empty.
    pub fn upsert(&mut self, mut s: SavedSearch) -> SavedSearch {
        if s.id.is_empty() {
            let base = format!("v{}", self.searches.len());
            let mut id = base.clone();
            let mut n = 1;
            while self.searches.iter().any(|x| x.id == id) {
                id = format!("{base}-{n}");
                n += 1;
            }
            s.id = id;
        }
        if let Some(existing) = self.searches.iter_mut().find(|x| x.id == s.id) {
            *existing = s.clone();
        } else {
            self.searches.push(s.clone());
        }
        s
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.searches.len();
        self.searches.retain(|s| s.id != id);
        self.searches.len() != before
    }
}

/// Threading headers for a reply to `msg`: `In-Reply-To` = its
/// Message-ID; `References` = its References ancestors plus itself,
/// oldest first, deduplicated.
pub fn reply_threading(msg: &Message) -> (Option<String>, Vec<String>) {
    let mut refs: Vec<String> = Vec::new();
    if let Some(h) = msg.header("References") {
        for tok in h.split_whitespace() {
            let id = tok.trim_matches(['<', '>']).to_string();
            if !id.is_empty() && !refs.contains(&id) {
                refs.push(id);
            }
        }
    }
    let parent = msg.message_id.clone().filter(|s| !s.trim().is_empty());
    if let Some(p) = &parent {
        let p = p.trim().trim_matches(['<', '>']).to_string();
        if !p.is_empty() && !refs.contains(&p) {
            refs.push(p);
        }
    }
    (parent, refs)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_roundtrip() {
        for (y, m, d) in [
            (1970, 1, 1),
            (2000, 2, 29),
            (2024, 12, 15),
            (1900, 3, 1),
            (1969, 12, 31),
        ] {
            assert_eq!(civil_from_days(days_from_civil(y, m, d)), (y, m, d));
        }
        assert_eq!(parse_ymd("1970-01-01"), Some(0));
        assert_eq!(weekday_from_days(0), 4); // Thursday
    }

    #[test]
    fn maildir_flags_roundtrip() {
        let f = Flags::SEEN | Flags::FLAGGED | Flags::ANSWERED;
        assert_eq!(f.to_maildir(), "FRS");
        assert_eq!(Flags::from_maildir("FRS"), f);
        assert!(Flags::default().is_unread());
    }

    #[test]
    fn search_tag_terms() {
        let q = SearchQuery::parse("Tag:\"To Do\" tag:Work x").resolve_tags(&TagSet::default());
        assert_eq!(
            q.terms,
            vec![
                SearchTerm::Tag("$label4".into()),
                SearchTerm::Tag("$label2".into()),
                SearchTerm::Text("x".into()),
            ]
        );
        let m = MessageMeta {
            subject: "x".into(),
            tags: vec!["$LABEL4".into(), "$label2".into()],
            ..Default::default()
        };
        assert!(q.matches_meta(&m));
        assert!(!SearchQuery::parse("tag:later")
            .resolve_tags(&TagSet::default())
            .matches_meta(&m));
        // A bare `tag:` is plain text, not an empty tag term.
        assert_eq!(
            SearchQuery::parse("tag:").terms,
            vec![SearchTerm::Text("tag:".into())]
        );
    }

    #[test]
    fn search_terms() {
        // Non-ASCII words must never panic when the parser peeks for a
        // `regex:` prefix: byte 6 may fall inside a multi-byte character.
        assert_eq!(SearchQuery::parse("coração").terms.len(), 1);
        assert_eq!(
            SearchQuery::parse("regex:ação").terms,
            vec![SearchTerm::Regex("ação".into())]
        );
        let q = SearchQuery::parse(
            "from:alice subject:\"hi there\" is:unread before:2025-01-01 has:attachment",
        );
        assert_eq!(q.terms.len(), 5);
        let mut m = Message {
            from: vec![MailAddress::named("Alice A", "alice@example.com")],
            subject: "Say hi there now".into(),
            date: Some(parse_ymd("2024-06-01").unwrap()),
            attachments: vec![Attachment {
                filename: Some("x.txt".into()),
                content_type: "text/plain".into(),
                data: vec![1],
                content_id: None,
                decoded_size: None,
                part_index: None,
            }],
            ..Default::default()
        };
        assert!(q.matches_message(&m));
        m.flags.insert(Flags::SEEN);
        assert!(!q.matches_message(&m));
    }

    #[test]
    fn search_regex_terms() {
        let m = Message {
            from: vec![MailAddress::named("Alice A", "alice@example.com")],
            to: vec![MailAddress::named("Bob", "bob@example.org")],
            subject: "Invoice 2026-0042".into(),
            text_body: "Please pay by Friday".into(),
            ..Default::default()
        };
        let meta = MessageMeta {
            id: "m1".into(),
            folder: "Inbox".into(),
            flags: Flags::default(),
            size: 0,
            internal_date: None,
            message_id: None,
            from: "Alice A <alice@example.com>".into(),
            to: "Bob <bob@example.org>".into(),
            subject: "Invoice 2026-0042".into(),
            date: None,
            has_attachments: false,
            tags: Vec::new(),
            references: Vec::new(),
        };
        let q = SearchQuery::parse("subject:\"/invoice \\d{4}-\\d{4}/\"");
        assert!(q.matches_message(&m));
        assert!(q.matches_meta(&meta));
        let q = SearchQuery::parse("from:regex:^alice@example\\.com$");
        assert!(q.matches_message(&m));
        let q = SearchQuery::parse("to:/example\\.org/ pay");
        assert!(q.matches_message(&m));
        assert!(!q.matches_meta(&meta));
        // Invalid regex matches nothing instead of panicking.
        let q = SearchQuery::parse("subject:/(unclosed/");
        assert!(!q.matches_message(&m));
    }

    #[test]
    fn saved_searches_upsert_remove_roundtrip() {
        let dir = std::env::temp_dir().join("rustbird-saved-searches-test");
        let _ = std::fs::remove_dir_all(&dir);
        let mut ss = SavedSearches::default();
        let a = ss.upsert(SavedSearch {
            id: String::new(),
            name: "Invoices".into(),
            query: "subject:/invoice/".into(),
            folder: Some("Inbox".into()),
        });
        assert_eq!(a.id, "v0");
        let b = ss.upsert(SavedSearch {
            id: String::new(),
            name: "Flagged".into(),
            query: "is:flagged".into(),
            folder: None,
        });
        assert_eq!(b.id, "v1");
        // Same id replaces in place.
        let a2 = ss.upsert(SavedSearch {
            id: a.id.clone(),
            name: "Invoices 2026".into(),
            query: "subject:/invoice 2026/".into(),
            folder: None,
        });
        assert_eq!(a2.id, "v0");
        assert_eq!(ss.searches.len(), 2);
        ss.save(&dir).unwrap();
        let loaded = SavedSearches::load(&dir);
        assert_eq!(loaded.searches, ss.searches);
        assert!(loaded.searches[0].folder.is_none());
        assert!(ss.remove("v0"));
        assert!(!ss.remove("v0"));
        assert_eq!(ss.searches.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vcard_roundtrip_and_upsert() {
        let mut ab = AddressBook::default();
        ab.upsert(Contact {
            id: "".into(),
            name: "Doe, Jane".into(),
            emails: vec!["jane@example.com".into()],
            phones: vec!["+1 555".into()],
            org: Some("ACME".into()),
            notes: None,
        });
        ab.upsert(Contact {
            id: "".into(),
            name: "Doe, Jane".into(),
            emails: vec!["jane@example.com".into(), "j@work.example".into()],
            phones: vec![],
            org: None,
            notes: Some("vip".into()),
        });
        assert_eq!(ab.contacts.len(), 1);
        assert_eq!(ab.contacts[0].emails.len(), 2);
        let parsed = AddressBook::from_vcard(&ab.to_vcard());
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "Doe, Jane");
        assert_eq!(parsed[0].org.as_deref(), Some("ACME"));
        assert_eq!(ab.search("J@WORK").len(), 1);
    }

    #[test]
    fn special_folder_spellings() {
        assert_eq!(special_folder("INBOX"), Some(SpecialFolder::Inbox));
        assert_eq!(
            special_folder("[Gmail]/Sent Mail"),
            Some(SpecialFolder::Sent)
        );
        assert_eq!(special_folder("Spam"), Some(SpecialFolder::Junk));
        assert_eq!(special_folder("Correio enviado"), Some(SpecialFolder::Sent));
        assert_eq!(
            special_folder("[Gmail]/Caixote do Lixo"),
            Some(SpecialFolder::Trash)
        );
        assert_eq!(special_folder("Rascunhos"), Some(SpecialFolder::Drafts));
        assert_eq!(special_folder("Projects/2026"), None);
    }

    #[test]
    fn folder_exclusion_patterns() {
        let pats = vec![
            "[Gmail]/All Mail".to_string(),
            "Spam".to_string(),
            "Labels/*".to_string(),
        ];
        assert!(folder_excluded("[Gmail]/All Mail", &pats));
        assert!(folder_excluded("[gmail]/all mail", &pats));
        assert!(folder_excluded("[Gmail]/Spam", &pats));
        assert!(folder_excluded("Labels/Work", &pats));
        assert!(!folder_excluded("INBOX", &pats));
        assert!(!folder_excluded("[Gmail]/Sent Mail", &pats));
        assert!(!folder_excluded("INBOX", &[]));
    }

    #[test]
    fn old_account_json_still_loads() {
        // Accounts written before OAuth/exclusions existed must load.
        let old = r#"{"id":"a","name":"A","email":"a@x","imap":{"host":"h","port":993,"security":"tls","username":"u"}}"#;
        let acc: Account = serde_json::from_str(old).unwrap();
        assert!(acc.imap.unwrap().oauth.is_none());
        assert!(acc.sync_exclude_folders.is_empty());
    }

    fn bare_account(id: &str, email: &str, imap: bool, pop3: bool) -> Account {
        let srv = |h: &str| ServerConfig {
            host: h.into(),
            port: 993,
            security: Security::Tls,
            username: email.into(),
            password_env: None,
            password_keychain: None,
            oauth: None,
        };
        Account {
            id: id.into(),
            name: email.into(),
            email: email.into(),
            imap: imap.then(|| srv("h")),
            pop3: pop3.then(|| srv("p")),
            smtp: None,
            signature: None,
            sync_exclude_folders: vec![],
            folder_prefix: None,
        }
    }

    #[test]
    fn upsert_account_preserves_id_on_relogin() {
        let mut p = Profile::default();
        assert_eq!(
            p.upsert_account(bare_account("custom-id", "Me@Example.com", true, false)),
            "custom-id"
        );
        // Relogin derives a different id (email local part) and casing:
        // must update in place, keep "custom-id" (sync maps key on it),
        // and not push a second account for the same email.
        assert_eq!(
            p.upsert_account(bare_account("me", "me@example.com", true, true)),
            "custom-id"
        );
        assert_eq!(p.accounts.len(), 1);
        assert_eq!(p.accounts[0].id, "custom-id");
        assert!(p.accounts[0].pop3.is_some());
        // A genuinely new account still appends under its own id.
        assert_eq!(
            p.upsert_account(bare_account("other", "other@example.com", true, false)),
            "other"
        );
        assert_eq!(p.accounts.len(), 2);
    }

    #[test]
    fn pop3_only_when_no_imap_unless_explicit() {
        let both = bare_account("a", "a@x", true, true);
        assert!(!both.should_sync_pop3(false, false));
        assert!(both.should_sync_pop3(false, true));
        assert!(!both.should_sync_pop3(true, false));
        let pop3_only = bare_account("a", "a@x", false, true);
        assert!(pop3_only.should_sync_pop3(false, false));
        assert!(!pop3_only.should_sync_pop3(true, false));
        let imap_only = bare_account("a", "a@x", true, false);
        assert!(!imap_only.should_sync_pop3(false, false));
        assert!(!imap_only.should_sync_pop3(false, true));
    }

    #[test]
    fn local_folder_for_remote_nests_paths() {
        assert_eq!(local_folder_for_remote("INBOX"), "Inbox");
        assert_eq!(local_folder_for_remote("A/B/C"), "A/B/C");
        assert_eq!(
            local_folder_for_remote("[Gmail]/Sent Mail"),
            "[Gmail]/Sent Mail"
        );
        assert_eq!(local_folder_for_remote("a.b/c.d"), "a_b/c_d");
        assert_eq!(local_folder_for_remote("INBOX/Sub"), "INBOX/Sub");
    }

    #[test]
    fn special_use_folders_map_to_local_specials() {
        let l = |v: &[(&str, &str)]| {
            let remote: Vec<(String, String)> = v
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect();
            map_remote_folders(&remote)
                .into_iter()
                .map(|(_, l)| l)
                .collect::<Vec<_>>()
        };
        // Gmail: special-use attributes win; labels stay nested.
        assert_eq!(
            l(&[
                ("INBOX", "\\HasNoChildren"),
                ("[Gmail]/Sent Mail", "\\HasNoChildren \\Sent"),
                ("[Gmail]/Drafts", "\\Drafts \\HasNoChildren"),
                ("[Gmail]/Bin", "\\HasNoChildren \\Trash"),
                ("[Gmail]/Spam", "\\HasNoChildren \\Junk"),
                ("[Gmail]/Important", "\\HasNoChildren \\Important"),
                ("[Gmail]/Starred", "\\Flagged \\HasNoChildren"),
                ("Sent", "\\HasNoChildren"),
                ("JIRA", "\\HasNoChildren"),
            ]),
            vec![
                "Inbox",
                "Sent",
                "Drafts",
                "Trash",
                "Junk",
                "[Gmail]/Important",
                "[Gmail]/Starred",
                "Sent (folder)",
                "JIRA",
            ]
        );
        // No special-use attributes: well-known names, top level or
        // under INBOX only; nested look-alikes stay where they are.
        assert_eq!(
            l(&[
                ("INBOX", ""),
                ("INBOX/Sent Items", ""),
                ("Deleted Items", ""),
                ("Projects/Sent", ""),
                ("Spam", ""),
                ("Junk", ""),
            ]),
            vec![
                "Inbox",
                "Sent",
                "Trash",
                "Projects/Sent",
                "Junk",
                "Junk (folder)"
            ]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn keychain_get_via_security_tool_and_password_precedence() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join("rustbird-keychain-test");
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-security");
        std::fs::write(&script, "#!/bin/sh\necho hunter2\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("RUSTBIRD_SECURITY_BIN", &script);
        let got = keychain_get("some-account");
        std::env::remove_var("RUSTBIRD_SECURITY_BIN");
        assert_eq!(got.as_deref(), Some("hunter2"));

        // password(): env var wins over keychain.
        std::env::set_var("RB_TEST_PW", "from-env");
        let cfg = ServerConfig {
            host: "h".into(),
            port: 993,
            security: Security::Tls,
            username: "u".into(),
            password_env: Some("RB_TEST_PW".into()),
            password_keychain: Some("acct".into()),
            oauth: None,
        };
        assert_eq!(cfg.password().as_deref(), Some("from-env"));
        std::env::remove_var("RB_TEST_PW");
    }
}
