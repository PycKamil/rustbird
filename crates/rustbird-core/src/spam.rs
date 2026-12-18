// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's mailnews/spam junk
// controls (MPL-2.0); see NOTICE.

//! Adaptive junk (spam) filtering: a trainable naive-Bayes classifier
//! over word/host tokens, modelled on Thunderbird's junk controls
//! (`mailnews/spam`). Training data lives in `<profile>/spam.json`:
//! per-token (ham, spam) message counts plus corpus sizes. Only
//! explicit user marks (Junk / Not Junk) train it; auto-classified
//! messages never do. The filter is inactive until both classes have
//! been trained on at least `MIN_TRAINING_MESSAGES` messages each,
//! mirroring Thunderbird's guidance (~100 of each to function).

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::{write_atomic, AddressBook, Message};

/// Minimum trained messages per class before scoring acts.
const MIN_TRAINING_MESSAGES: u32 = 100;
/// Spam probability at/above which a message counts as junk
/// (Thunderbird's default threshold is 90%).
const JUNK_THRESHOLD: f64 = 0.90;
/// Most informative tokens combined per score.
const MAX_TOKENS_SCORED: usize = 128;
/// Minimum known tokens needed for any evidence-based score.
const MIN_KNOWN_TOKENS: usize = 3;
/// Prune single-occurrence tokens when the table grows past this.
const MAX_TOKENS: usize = 500_000;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SpamFilter {
    #[serde(default)]
    pub ham_msgs: u32,
    #[serde(default)]
    pub spam_msgs: u32,
    /// Token -> [ham_messages_containing_it, spam_messages_containing_it].
    #[serde(default)]
    pub tokens: HashMap<String, [u32; 2]>,
}

impl SpamFilter {
    pub fn load(dir: &Path) -> Self {
        match std::fs::read(dir.join("spam.json")) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }
    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        write_atomic(
            &dir.join("spam.json"),
            &serde_json::to_vec_pretty(self).unwrap(),
        )
    }
    pub fn reset(&mut self) {
        *self = Self::default();
    }
    pub fn is_trained(&self) -> bool {
        self.ham_msgs >= MIN_TRAINING_MESSAGES && self.spam_msgs >= MIN_TRAINING_MESSAGES
    }
    pub fn train_ham(&mut self, msg: &Message) {
        self.ham_msgs += 1;
        self.train(msg, 0);
    }
    pub fn train_spam(&mut self, msg: &Message) {
        self.spam_msgs += 1;
        self.train(msg, 1);
    }
    fn train(&mut self, msg: &Message, class: usize) {
        for tok in tokens_of(msg) {
            self.tokens.entry(tok).or_default()[class] += 1;
        }
        if self.tokens.len() > MAX_TOKENS {
            self.tokens.retain(|_, c| c[0] + c[1] > 1);
        }
    }
    /// Spam probability in `[0, 1]`, or `None` when the filter is
    /// untrained or the message has too little known vocabulary.
    pub(crate) fn score(&self, msg: &Message) -> Option<f64> {
        if !self.is_trained() {
            return None;
        }
        let mut evidence: Vec<f64> = Vec::new();
        for tok in tokens_of(msg) {
            let Some(&[ham, spam]) = self.tokens.get(&tok) else {
                continue;
            };
            let p = ((spam + 1) as f64 / (spam + ham + 2) as f64).clamp(0.01, 0.99);
            evidence.push((p / (1.0 - p)).ln());
        }
        if evidence.len() < MIN_KNOWN_TOKENS {
            return None;
        }
        evidence.sort_by(|a, b| {
            b.abs()
                .partial_cmp(&a.abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let prior = ((self.spam_msgs + 1) as f64 / (self.ham_msgs + 1) as f64).ln();
        let log_odds = prior + evidence.iter().take(MAX_TOKENS_SCORED).sum::<f64>();
        Some(1.0 / (1.0 + (-log_odds).exp()))
    }
    pub fn is_junk(&self, msg: &Message) -> bool {
        self.score(msg).is_some_and(|s| s >= JUNK_THRESHOLD)
    }
}

/// Whether the profile's junk filter is enabled. The flag lives in
/// `settings.json` (`junk_filter_enabled`, written by the GUI);
/// absent/unreadable means enabled, matching Thunderbird's default.
pub fn junk_filter_enabled(dir: &Path) -> bool {
    match std::fs::read(dir.join("settings.json")) {
        Ok(b) => serde_json::from_slice::<serde_json::Value>(&b)
            .ok()
            .and_then(|v| v.get("junk_filter_enabled").and_then(|x| x.as_bool()))
            .unwrap_or(true),
        Err(_) => true,
    }
}

/// True when any sender of `msg` is in the address book (Thunderbird
/// never marks whitelisted senders as junk).
pub fn sender_whitelisted(msg: &Message, ab: &AddressBook) -> bool {
    msg.from.iter().any(|a| {
        ab.contacts
            .iter()
            .any(|c| c.emails.iter().any(|e| e.eq_ignore_ascii_case(&a.email)))
    })
}

/// Distinct tokens of a message: `s:` subject words, `f:` sender
/// words/domain, `b:` body words, `u:` URL hosts. Words are
/// lowercased alphanumeric runs of 3..=30 chars. Attachments are
/// ignored; for html-only mail `text_body` already holds the derived
/// plain-text fallback.
fn tokens_of(msg: &Message) -> Vec<String> {
    let mut set: HashSet<String> = HashSet::new();
    words_into(&msg.subject, "s:", &mut set);
    for a in &msg.from {
        if let Some((_, domain)) = a.email.rsplit_once('@') {
            let domain = domain.trim().to_ascii_lowercase();
            if !domain.is_empty() {
                set.insert(format!("f:{domain}"));
            }
        }
        if let Some(name) = &a.name {
            words_into(name, "f:", &mut set);
        }
    }
    words_into(&msg.text_body, "b:", &mut set);
    for text in [&msg.text_body, msg.html_body.as_deref().unwrap_or("")] {
        for host in url_hosts(text) {
            set.insert(format!("u:{host}"));
        }
    }
    set.into_iter().collect()
}

fn words_into(text: &str, prefix: &str, set: &mut HashSet<String>) {
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        let n = word.chars().count();
        if (3..=30).contains(&n) {
            set.insert(format!("{}{}", prefix, word.to_lowercase()));
        }
    }
}

fn url_hosts(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in text.split_whitespace() {
        let tok = tok.trim_matches(|c| {
            matches!(
                c,
                '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | ',' | ';'
            )
        });
        let lower = tok.to_ascii_lowercase();
        let Some(rest) = lower
            .strip_prefix("http://")
            .or_else(|| lower.strip_prefix("https://"))
        else {
            continue;
        };
        let host = rest.split('/').next().unwrap_or("");
        let host = host.split(':').next().unwrap_or("");
        let host = host.trim_end_matches(['.', '?', '!', ')', ']']);
        if host.contains('.') {
            out.push(host.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MailAddress;

    fn msg(subject: &str, body: &str) -> Message {
        Message {
            subject: subject.into(),
            text_body: body.into(),
            from: vec![MailAddress::plain("sender@sender.example")],
            ..Default::default()
        }
    }

    fn trained_filter() -> SpamFilter {
        let mut f = SpamFilter::default();
        for i in 0..MIN_TRAINING_MESSAGES {
            f.train_ham(&msg(
                &format!("team lunch meeting notes {i}"),
                "the quarterly report and meeting agenda for lunch with the team tomorrow",
            ));
            f.train_spam(&msg(
                &format!("free casino winning prize {i}"),
                "claim your free casino bonus now winner congratulations you won money lottery prize",
            ));
        }
        f
    }

    #[test]
    fn untrained_filter_never_scores() {
        let f = SpamFilter::default();
        assert!(!f.is_trained());
        assert_eq!(f.score(&msg("free casino", "free casino winning")), None);
        let mut g = SpamFilter::default();
        for _ in 0..MIN_TRAINING_MESSAGES {
            g.train_spam(&msg("free casino", "free casino winning prize money"));
        }
        assert!(!g.is_trained(), "spam-only training must not activate");
        assert_eq!(g.score(&msg("free casino", "free casino winning")), None);
    }

    #[test]
    fn trained_filter_separates_spam_and_ham() {
        let f = trained_filter();
        assert!(f.is_trained());
        let spam = msg(
            "free casino winning",
            "claim your free casino bonus now winner you won money",
        );
        let ham = msg(
            "team lunch meeting",
            "quarterly report meeting agenda for lunch tomorrow",
        );
        assert!(
            f.score(&spam).unwrap() > 0.9,
            "spam score {:?}",
            f.score(&spam)
        );
        assert!(
            f.score(&ham).unwrap() < 0.1,
            "ham score {:?}",
            f.score(&ham)
        );
        assert!(f.is_junk(&spam));
        assert!(!f.is_junk(&ham));
    }

    #[test]
    fn repetition_and_unknown_vocabulary_do_not_move_score() {
        let f = trained_filter();
        let once = msg("free casino", "free casino winning prize");
        let repeated = msg(
            "free casino",
            "free casino winning prize free casino winning prize free casino",
        );
        assert_eq!(f.score(&once), f.score(&repeated));
        // No known tokens at all: no evidence, no score (prior alone never junks).
        assert_eq!(f.score(&msg("zqxwkj", "blorple snazzle wumpus")), None);
    }

    #[test]
    fn tokens_are_prefixed_and_deduplicated() {
        let m = msg(
            "Free free FREE",
            "free free from https://Bad.Example.COM:8080/x?q=1 and www.example.org",
        );
        let toks = tokens_of(&m);
        assert!(toks.iter().any(|i| i == "s:free"), "{toks:?}");
        assert!(toks.iter().any(|i| i == "b:free"), "{toks:?}");
        assert!(toks.iter().any(|i| i == "f:sender.example"), "{toks:?}");
        assert!(toks.iter().any(|i| i == "u:bad.example.com"), "{toks:?}");
        assert_eq!(toks.iter().filter(|t| *t == "b:free").count(), 1);
    }

    #[test]
    fn whitelist_matches_address_book_case_insensitively() {
        let mut ab = AddressBook::default();
        ab.upsert(crate::Contact {
            name: "Al".into(),
            emails: vec!["Alice@Example.com".into()],
            ..Default::default()
        });
        let m = Message {
            from: vec![MailAddress::plain("alice@example.com")],
            ..Default::default()
        };
        assert!(sender_whitelisted(&m, &ab));
        let m2 = msg("x", "y");
        assert!(!sender_whitelisted(&m2, &ab));
    }

    #[test]
    fn enabled_defaults_true_without_settings_file() {
        let dir = std::env::temp_dir().join("rustbird-spam-test-none");
        assert!(junk_filter_enabled(&dir));
    }
}
