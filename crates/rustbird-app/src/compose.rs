// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Shared compose helpers used by both desktop frontends: strict recipient
//! validation/splitting (including pasted lists and quoted display names).

use rustbird_core::MailAddress;

pub const RECIPIENT_INVALID: &str = "Enter a valid email address (for example, name@example.com).";

pub fn valid_email_addr(email: &str) -> bool {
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

/// Parse one recipient (`address`, `Name <address>` or `Name address`).
pub fn parse_recipient(text: &str) -> Result<MailAddress, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains('\r') || trimmed.contains('\n') {
        return Err(RECIPIENT_INVALID.into());
    }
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

/// Split pasted/typed recipient text into individual address chunks.
/// Commas, semicolons, tabs and newlines separate addresses; quotes and
/// angle brackets protect display names (`"Doe, Jane" <jane@example.com>`).
/// A bare whitespace-separated run of addresses also splits into chips.
pub fn split_recipient_chunks(text: &str) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut angle = 0usize;
    for ch in text.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(ch);
            }
            '<' if !in_quotes => {
                angle += 1;
                cur.push(ch);
            }
            '>' if !in_quotes && angle > 0 => {
                angle -= 1;
                cur.push(ch);
            }
            ',' | ';' | '\n' | '\r' | '\t' if !in_quotes && angle == 0 => {
                let trimmed = cur.trim().to_string();
                if !trimmed.is_empty() {
                    chunks.push(trimmed);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let trimmed = cur.trim().to_string();
    if !trimmed.is_empty() {
        chunks.push(trimmed);
    }
    let mut out = Vec::new();
    for part in chunks {
        let contains_angle = part.contains('<');
        let at_tokens = part
            .split_whitespace()
            .filter(|w| w.contains('@') && !w.starts_with('<') && !w.ends_with('>'))
            .count();
        if !contains_angle && at_tokens > 1 {
            for tok in part.split_whitespace() {
                let tok = tok.trim_matches(|c| c == '(' || c == ')' || c == '"' || c == '\'');
                if !tok.is_empty() {
                    out.push(tok.to_string());
                }
            }
        } else {
            out.push(part);
        }
    }
    out
}

/// Parse a pasted recipient list into validated mailboxes.
pub fn parse_recipient_list(text: &str) -> Result<Vec<MailAddress>, String> {
    let mut out = Vec::new();
    for chunk in split_recipient_chunks(text) {
        out.push(parse_recipient(chunk.trim())?);
    }
    if out.is_empty() {
        return Err(RECIPIENT_INVALID.into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_lists_quoted_names_and_validation() {
        let list =
            parse_recipient_list("a@x.com, \"Doe, Jane\" <jane@y.com>; b@z.com\nc@w.com").unwrap();
        assert_eq!(list.len(), 4);
        assert_eq!(list[1].email, "jane@y.com");
        assert_eq!(list[1].name.as_deref(), Some("Doe, Jane"));
        let bare = parse_recipient_list("one@x.com two@y.com").unwrap();
        assert_eq!(bare.len(), 2);
        assert!(parse_recipient_list("bad-address").is_err());
    }
}
