// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Account/identity migration modelled on Mozilla Thunderbird's prefs.js
// (MPL-2.0); see NOTICE.

//! Migrate Thunderbird account identities (email, full name, HTML
//! signature) and IMAP/POP3/SMTP server settings from `prefs.js` into the
//! Rustbird profile. Existing accounts are matched by email: their ids and
//! settings are preserved, and only missing signatures/names are filled in.

use rustbird_core::{Account, Profile, Security, ServerConfig};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrefValue {
    Str(String),
    Int(i64),
    Bool(bool),
}

impl PrefValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            PrefValue::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            PrefValue::Int(n) => Some(*n),
            _ => None,
        }
    }
}

/// Minimal parser for Thunderbird's `prefs.js`: each line is
/// `user_pref("key", value);` with quoted-string, integer or boolean
/// values. Unknown lines are ignored.
pub fn parse_prefs_js(text: &str) -> BTreeMap<String, PrefValue> {
    let mut out = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        if !line.starts_with("user_pref(") {
            continue;
        }
        let rest = &line["user_pref(".len()..];
        let Some((key, after_key)) = parse_quoted(rest) else {
            continue;
        };
        let after_key = after_key.trim_start();
        let Some(after_comma) = after_key.strip_prefix(',') else {
            continue;
        };
        let val = after_comma.trim();
        let value = if val.starts_with('"') {
            match parse_quoted(val) {
                Some((s, _)) => PrefValue::Str(s),
                None => continue,
            }
        } else {
            let token: String = val
                .chars()
                .take_while(|c| !matches!(c, ')' | ';' | ' ' | '\t' | '\r' | '\n'))
                .collect();
            if token == "true" {
                PrefValue::Bool(true)
            } else if token == "false" {
                PrefValue::Bool(false)
            } else if let Ok(n) = token.parse::<i64>() {
                PrefValue::Int(n)
            } else {
                continue;
            }
        };
        out.insert(key, value);
    }
    out
}

/// Parse a double-quoted JS string at the start of `s` (after trimming
/// leading whitespace), returning the unescaped value and the remainder.
fn parse_quoted(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if first != '"' {
        return None;
    }
    let mut out = String::new();
    while let Some((idx, c)) = chars.next() {
        match c {
            '"' => return Some((out, &s[idx + 1..])),
            '\\' => {
                let (_, esc) = chars.next()?;
                match esc {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    'u' => {
                        let mut hex = String::new();
                        for _ in 0..4 {
                            if let Some((_, h)) = chars.next() {
                                hex.push(h);
                            }
                        }
                        if let Ok(n) = u32::from_str_radix(&hex, 16) {
                            if let Some(ch) = char::from_u32(n) {
                                out.push(ch);
                            }
                        }
                    }
                    'x' => {
                        let mut hex = String::new();
                        for _ in 0..2 {
                            if let Some((_, h)) = chars.next() {
                                hex.push(h);
                            }
                        }
                        if let Ok(n) = u32::from_str_radix(&hex, 16) {
                            if let Some(ch) = char::from_u32(n) {
                                out.push(ch);
                            }
                        }
                    }
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    None
}

fn get_ci<'a>(prefs: &'a BTreeMap<String, PrefValue>, key: &str) -> Option<&'a PrefValue> {
    if let Some(v) = prefs.get(key) {
        return Some(v);
    }
    prefs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

fn get_str(prefs: &BTreeMap<String, PrefValue>, key: &str) -> Option<String> {
    get_ci(prefs, key)
        .and_then(PrefValue::as_str)
        .map(str::to_string)
}

#[allow(dead_code)]
fn get_i64(prefs: &BTreeMap<String, PrefValue>, key: &str) -> Option<i64> {
    get_ci(prefs, key).and_then(PrefValue::as_i64)
}

fn socket_security(code: Option<i64>) -> Security {
    match code {
        Some(3) => Security::Tls,
        Some(2) => Security::StartTls,
        _ => Security::Plain,
    }
}

fn sanitize_id_part(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct AccountMigration {
    pub profiles: usize,
    pub identities_seen: usize,
    pub accounts_added: usize,
    pub signatures_filled: usize,
}

/// Field value of `mail.*` prefs for a named object, e.g.
/// `mail.server.<name>.<field>` and `mail.identity.<name>.<field>`.
fn collect_named<'a>(
    prefs: &'a BTreeMap<String, PrefValue>,
    prefix: &str,
) -> BTreeMap<String, BTreeMap<String, &'a PrefValue>> {
    let mut out: BTreeMap<String, BTreeMap<String, &'a PrefValue>> = BTreeMap::new();
    for (k, v) in prefs {
        let Some(rest) = k.strip_prefix(prefix) else {
            continue;
        };
        let Some((name, field)) = rest.split_once('.') else {
            continue;
        };
        if name.is_empty() || field.is_empty() {
            continue;
        }
        out.entry(name.to_string())
            .or_default()
            .insert(field.to_string(), v);
    }
    out
}

fn field_get<'a>(
    fields: &'a BTreeMap<String, &'a PrefValue>,
    field: &str,
) -> Option<&'a PrefValue> {
    if let Some(v) = fields.get(field) {
        return Some(*v);
    }
    fields
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(field))
        .map(|(_, v)| *v)
}

fn field_str(fields: &BTreeMap<String, &PrefValue>, field: &str) -> Option<String> {
    field_get(fields, field)
        .and_then(PrefValue::as_str)
        .map(str::to_string)
}

fn field_i64(fields: &BTreeMap<String, &PrefValue>, field: &str) -> Option<i64> {
    field_get(fields, field).and_then(PrefValue::as_i64)
}

fn server_config(
    fields: &BTreeMap<String, &PrefValue>,
    kind: &str,
    fallback_user: &str,
) -> Option<ServerConfig> {
    let host = field_str(fields, "hostname")?.trim().to_string();
    if host.is_empty() {
        return None;
    }
    let sec = socket_security(field_i64(fields, "socketType"));
    let default_port = match kind {
        "pop3" => {
            if sec == Security::Tls {
                995
            } else {
                110
            }
        }
        _ => {
            if sec == Security::Tls {
                993
            } else {
                143
            }
        }
    };
    let port = field_i64(fields, "port")
        .filter(|p| *p > 0 && *p <= u16::MAX as i64)
        .map(|p| p as u16)
        .unwrap_or(default_port);
    let username = field_str(fields, "userName")
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| fallback_user.to_string());
    Some(ServerConfig {
        host,
        port,
        security: sec,
        username,
        password_env: None,
        password_keychain: None,
        oauth: None,
    })
}

fn smtp_config(fields: &BTreeMap<String, &PrefValue>, fallback_user: &str) -> Option<ServerConfig> {
    let host = field_str(fields, "hostname")?.trim().to_string();
    if host.is_empty() {
        return None;
    }
    let sec = socket_security(field_i64(fields, "try_ssl"));
    let default_port = match sec {
        Security::Tls => 465,
        Security::StartTls => 587,
        Security::Plain => 25,
    };
    let port = field_i64(fields, "port")
        .filter(|p| *p > 0 && *p <= u16::MAX as i64)
        .map(|p| p as u16)
        .unwrap_or(default_port);
    let username = field_str(fields, "username")
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| fallback_user.to_string());
    Some(ServerConfig {
        host,
        port,
        security: sec,
        username,
        password_env: None,
        password_keychain: None,
        oauth: None,
    })
}

type IdentityCandidate = (
    String,
    String,
    Option<String>,
    Option<ServerConfig>,
    Option<ServerConfig>,
    Option<ServerConfig>,
    String,
);

fn identity_candidates(prefs: &BTreeMap<String, PrefValue>) -> Vec<IdentityCandidate> {
    // (identity_id, email, full_name, imap, pop3, smtp, signature)
    let identities = collect_named(prefs, "mail.identity.");
    let servers = collect_named(prefs, "mail.server.");
    let smtps = collect_named(prefs, "mail.smtp.server.");
    let default_smtp = get_str(prefs, "mail.smtp.defaultserver");

    // Accounts ordered by their numeric account index so first launch
    // order matches Thunderbird's account list.
    let mut accounts: Vec<(u64, String, Option<String>)> = Vec::new();
    for (k, v) in prefs {
        let Some(rest) = k.strip_prefix("mail.account.account") else {
            continue;
        };
        let Some((idx_str, suffix)) = rest.split_once('.') else {
            continue;
        };
        if suffix != "identities" {
            continue;
        }
        let Ok(idx) = idx_str.parse::<u64>() else {
            continue;
        };
        if let PrefValue::Str(ids) = v {
            let server = prefs
                .get(&format!("mail.account.account{idx}.server"))
                .and_then(PrefValue::as_str)
                .map(str::to_string);
            accounts.push((idx, ids.clone(), server));
        }
    }
    accounts.sort_by_key(|(i, _, _)| *i);
    let mut out = Vec::new();
    for (_, ids, account_server) in accounts {
        for identity_id in ids.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let Some(ident) = identities.get(identity_id) else {
                continue;
            };
            let email = field_str(ident, "useremail")
                .unwrap_or_default()
                .trim()
                .to_string();
            if email.is_empty() {
                continue;
            }
            let full_name = field_str(ident, "fullName")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let signature = field_str(ident, "htmlSigText").filter(|s| !s.trim().is_empty());
            let mut imap = None;
            let mut pop3 = None;
            if let Some(srv_name) = account_server.as_deref() {
                if let Some(srv) = servers.get(srv_name) {
                    let typ = field_str(srv, "type")
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    match typ.as_str() {
                        "imap" => imap = server_config(srv, "imap", &email),
                        "pop3" => pop3 = server_config(srv, "pop3", &email),
                        _ => {}
                    }
                }
            }
            let smtp_name = field_str(ident, "smtpServer").or_else(|| default_smtp.clone());
            let smtp = smtp_name
                .as_deref()
                .and_then(|n| smtps.get(n))
                .and_then(|s| smtp_config(s, &email));
            out.push((
                identity_id.to_string(),
                email,
                full_name,
                imap,
                pop3,
                smtp,
                signature.unwrap_or_default(),
            ));
        }
    }
    out
}

/// Merge one Thunderbird `prefs.js` into `profile`.
pub fn migrate_accounts_from_prefs(profile: &mut Profile, prefs_text: &str) -> AccountMigration {
    let prefs = parse_prefs_js(prefs_text);
    let mut summary = AccountMigration {
        profiles: 1,
        ..Default::default()
    };
    for (identity_id, email, full_name, imap, pop3, smtp, signature) in identity_candidates(&prefs)
    {
        summary.identities_seen += 1;
        if let Some(existing) = profile
            .accounts
            .iter_mut()
            .find(|a| a.email.eq_ignore_ascii_case(&email))
        {
            if existing.name.trim().is_empty() {
                if let Some(n) = full_name.as_deref() {
                    existing.name = n.to_string();
                }
            }
            if existing
                .signature
                .as_deref()
                .map(|s| s.trim().is_empty())
                .unwrap_or(true)
                && !signature.trim().is_empty()
            {
                existing.signature = Some(signature);
                summary.signatures_filled += 1;
            }
            continue;
        }
        let mut id = format!("tb-{}", sanitize_id_part(&email));
        if id == "tb-" || id.is_empty() {
            id = format!("tb-{}", sanitize_id_part(&identity_id));
        }
        if profile.accounts.iter().any(|a| a.id == id) {
            let suffix = sanitize_id_part(&identity_id);
            let base = id.clone();
            let mut cand = format!("{base}-{suffix}");
            let mut n = 2;
            while profile.accounts.iter().any(|a| a.id == cand) {
                cand = format!("{base}-{n}");
                n += 1;
            }
            id = cand;
        }
        let name =
            full_name.unwrap_or_else(|| email.split('@').next().unwrap_or(&email).to_string());
        profile.accounts.push(Account {
            id,
            name,
            email,
            imap,
            pop3,
            smtp,
            signature: if signature.trim().is_empty() {
                None
            } else {
                Some(signature)
            },
            sync_exclude_folders: Vec::new(),
            folder_prefix: None,
        });
        summary.accounts_added += 1;
    }
    summary
}

/// Merge Thunderbird accounts from the given explicit profile directories.
pub fn migrate_accounts_from_roots(profile: &mut Profile, roots: &[PathBuf]) -> AccountMigration {
    let mut summary = AccountMigration::default();
    for root in roots {
        let prefs_path = if root.is_file() {
            root.clone()
        } else {
            root.join("prefs.js")
        };
        let Ok(text) = std::fs::read(&prefs_path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&text);
        let one = migrate_accounts_from_prefs(profile, &text);
        summary.profiles += one.profiles;
        summary.identities_seen += one.identities_seen;
        summary.accounts_added += one.accounts_added;
        summary.signatures_filled += one.signatures_filled;
    }
    summary
}

/// Merge Thunderbird accounts from auto-discovered Thunderbird profiles.
pub fn migrate_accounts(profile: &mut Profile) -> AccountMigration {
    let roots = rustbird_store::discover_thunderbird_profile_dirs();
    migrate_accounts_from_roots(profile, &roots)
}

/// Whether a Thunderbird profile directory has a `prefs.js` (used by tests
/// and callers that want to know if account migration has input).
#[allow(dead_code)]
pub fn has_prefs(profile_dir: &Path) -> bool {
    profile_dir.join("prefs.js").is_file()
}

const ACCOUNTS_MARKER: &str = ".rustbird-thunderbird-accounts-migrated";

/// Whether the one-time automatic Thunderbird account migration has already
/// run for this Rustbird profile. Keeps deleted imported accounts from being
/// re-added on every launch.
pub fn accounts_migration_done(profile_dir: &Path) -> bool {
    profile_dir.join(ACCOUNTS_MARKER).is_file()
}

/// Record that automatic Thunderbird account migration has run.
pub fn mark_accounts_migration_done(profile_dir: &Path) {
    let _ = std::fs::write(profile_dir.join(ACCOUNTS_MARKER), b"1\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREFS: &str = r#"
// Mozilla User Preferences
user_pref("mail.account.account1.identities", "id1");
user_pref("mail.account.account1.server", "server1");
user_pref("mail.account.account2.server", "server2");
user_pref("mail.account.account3.identities", "id2,id3");
user_pref("mail.account.account3.server", "server3");
user_pref("mail.identity.id1.useremail", "alice@example.com");
user_pref("mail.identity.id1.fullName", "Alice \"A\" Example");
user_pref("mail.identity.id1.htmlSigText", "<b>Alice</b>\nLine two");
user_pref("mail.identity.id1.smtpServer", "smtp1");
user_pref("mail.identity.id2.useremail", "bob@example.org");
user_pref("mail.identity.id2.fullName", "Bob");
user_pref("mail.identity.id3.useremail", "bob2@example.org");
user_pref("mail.identity.id3.smtpServer", "smtp1");
user_pref("mail.server.server1.type", "imap");
user_pref("mail.server.server1.hostname", "imap.example.com");
user_pref("mail.server.server1.port", 993);
user_pref("mail.server.server1.socketType", 3);
user_pref("mail.server.server1.userName", "alice@example.com");
user_pref("mail.server.server2.type", "none");
user_pref("mail.server.server2.hostname", "Local Folders");
user_pref("mail.server.server2.userName", "nobody");
user_pref("mail.server.server3.type", "pop3");
user_pref("mail.server.server3.hostname", "pop.example.org");
user_pref("mail.server.server3.port", 110);
user_pref("mail.server.server3.socketType", 2);
user_pref("mail.server.server3.userName", "bob");
user_pref("mail.smtp.server.smtp1.hostname", "smtp.example.com");
user_pref("mail.smtp.server.smtp1.port", 465);
user_pref("mail.smtp.server.smtp1.try_ssl", 3);
user_pref("mail.smtp.server.smtp1.username", "alice@example.com");
"#;

    #[test]
    fn parses_prefs_lines_with_strings_and_escapes() {
        let prefs = parse_prefs_js(PREFS);
        assert_eq!(
            get_str(&prefs, "mail.identity.id1.fullName").as_deref(),
            Some("Alice \"A\" Example")
        );
        assert_eq!(
            get_str(&prefs, "mail.identity.id1.htmlSigText").as_deref(),
            Some("<b>Alice</b>\nLine two")
        );
        assert_eq!(get_i64(&prefs, "mail.server.server1.port"), Some(993));
    }

    #[test]
    fn migrates_accounts_servers_and_signatures() {
        let mut profile = Profile::default();
        let s = migrate_accounts_from_prefs(&mut profile, PREFS);
        assert_eq!(s.accounts_added, 3, "{s:?}");
        assert_eq!(profile.accounts.len(), 3);
        let a = &profile.accounts[0];
        assert_eq!(a.email, "alice@example.com");
        assert_eq!(a.name, "Alice \"A\" Example");
        assert_eq!(a.signature.as_deref(), Some("<b>Alice</b>\nLine two"));
        let imap = a.imap.as_ref().unwrap();
        assert_eq!(imap.host, "imap.example.com");
        assert_eq!(imap.port, 993);
        assert_eq!(imap.security, Security::Tls);
        let smtp = a.smtp.as_ref().unwrap();
        assert_eq!(smtp.host, "smtp.example.com");
        assert_eq!(smtp.port, 465);
        assert_eq!(smtp.security, Security::Tls);
        assert_eq!(smtp.username, "alice@example.com");
        let b = &profile.accounts[1];
        assert_eq!(b.email, "bob@example.org");
        assert!(b.imap.is_none());
        let pop = b.pop3.as_ref().unwrap();
        assert_eq!(pop.host, "pop.example.org");
        assert_eq!(pop.port, 110);
        assert_eq!(pop.security, Security::StartTls);
        assert_eq!(pop.username, "bob");
        // Local Folders account (server2) is not migrated.
        assert!(!profile.accounts.iter().any(|x| x.email.contains("nobody")));
        // Second pass adds nothing.
        let s2 = migrate_accounts_from_prefs(&mut profile, PREFS);
        assert_eq!(s2.accounts_added, 0);
        assert_eq!(profile.accounts.len(), 3);
    }

    #[test]
    fn preserves_existing_id_and_fills_missing_signature() {
        let mut profile = Profile {
            accounts: vec![Account {
                id: "keep-me".into(),
                name: "Alice".into(),
                email: "ALICE@example.com".into(),
                imap: None,
                pop3: None,
                smtp: None,
                signature: None,
                sync_exclude_folders: vec![],
                folder_prefix: None,
            }],
        };
        let s = migrate_accounts_from_prefs(&mut profile, PREFS);
        assert_eq!(s.accounts_added, 2);
        assert_eq!(s.signatures_filled, 1);
        let a = profile.accounts.iter().find(|a| a.id == "keep-me").unwrap();
        assert_eq!(a.email, "ALICE@example.com");
        assert_eq!(a.signature.as_deref(), Some("<b>Alice</b>\nLine two"));
        // Existing non-empty signature is not overwritten.
        let mut prefs2 = String::from(PREFS);
        prefs2.push_str("user_pref(\"mail.identity.id1.htmlSigText\", \"new sig\");\n");
        let before = a.signature.clone();
        migrate_accounts_from_prefs(&mut profile, &prefs2);
        let a = profile.accounts.iter().find(|a| a.id == "keep-me").unwrap();
        assert_eq!(a.signature, before);
    }

    #[test]
    fn migrates_from_explicit_root_profile() {
        let dir = std::env::temp_dir().join(format!(
            "rustbird-tb-prefs-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("prefs.js"), PREFS).unwrap();
        assert!(has_prefs(&dir));
        let mut profile = Profile::default();
        let s = migrate_accounts_from_roots(&mut profile, std::slice::from_ref(&dir));
        assert_eq!(s.profiles, 1);
        assert_eq!(s.accounts_added, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accounts_migration_marker_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "rustbird-tb-marker-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!accounts_migration_done(&dir));
        mark_accounts_migration_done(&dir);
        assert!(accounts_migration_done(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
