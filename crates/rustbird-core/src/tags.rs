// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's tag service
// (mailnews/base/src/nsMsgTagService.cpp) (MPL-2.0); see NOTICE.

//! Message tags (Thunderbird: nsMsgTagService). A tag is a display
//! name and a color attached to an IMAP keyword, the key stored on
//! messages and synced to the server. Definitions live in
//! `<profile>/tags.json`; a missing file means Thunderbird's five
//! defaults (`$label1`–`$label5`: Important, Work, Personal, To Do,
//! Later), so tags set by Thunderbird on a shared IMAP account show up
//! under the same names. Per-message assignments are kept by the
//! store (keyed by message key), not here.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagDef {
    /// IMAP keyword stored on messages, e.g. `$label1` or `project-x`.
    pub key: String,
    /// Display name.
    pub name: String,
    /// `#rrggbb`.
    pub color: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSet {
    #[serde(default)]
    pub tags: Vec<TagDef>,
}

impl Default for TagSet {
    fn default() -> Self {
        let def = |key: &str, name: &str, color: &str| TagDef {
            key: key.into(),
            name: name.into(),
            color: color.into(),
        };
        // Thunderbird's built-in tags (mailnews.labels.*).
        TagSet {
            tags: vec![
                def("$label1", "Important", "#ff0000"),
                def("$label2", "Work", "#ff9900"),
                def("$label3", "Personal", "#009900"),
                def("$label4", "To Do", "#3333ff"),
                def("$label5", "Later", "#993399"),
            ],
        }
    }
}

/// Color shown for keywords that have no definition.
pub const UNDEFINED_TAG_COLOR: &str = "#8c959f";

impl TagSet {
    fn path(dir: &Path) -> PathBuf {
        dir.join("tags.json")
    }

    pub fn load(dir: &Path) -> TagSet {
        match crate::secure::read_profile_bytes(dir, &Self::path(dir)) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
            Err(_) => TagSet::default(),
        }
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        crate::secure::write_profile_bytes(
            dir,
            &Self::path(dir),
            &serde_json::to_vec_pretty(self).unwrap(),
            true,
        )
    }

    /// Definition for a stored keyword (keywords compare
    /// case-insensitively, as IMAP does).
    pub fn get(&self, key: &str) -> Option<&TagDef> {
        self.tags.iter().find(|t| t.key.eq_ignore_ascii_case(key))
    }

    /// Display name for a keyword: its definition's name, else the
    /// keyword itself.
    pub fn display_name<'a>(&'a self, key: &'a str) -> &'a str {
        self.get(key).map(|t| t.name.as_str()).unwrap_or(key)
    }

    pub fn color<'a>(&'a self, key: &str) -> &'a str {
        self.get(key)
            .map(|t| t.color.as_str())
            .unwrap_or(UNDEFINED_TAG_COLOR)
    }

    /// Resolve user input (a display name or a keyword) to a keyword.
    /// Unknown names resolve to the keyword a new tag of that name
    /// would get, so `tag:foo` still matches a server keyword `foo`.
    pub fn resolve(&self, name_or_key: &str) -> String {
        if let Some(t) = self.get(name_or_key) {
            return t.key.clone();
        }
        if let Some(t) = self
            .tags
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name_or_key))
        {
            return t.key.clone();
        }
        keyword_for_name(name_or_key)
    }

    /// Add a tag named `name`, returning its keyword. An existing tag
    /// with the same name (case-insensitive) is returned unchanged;
    /// a keyword clash gets a numeric suffix.
    pub fn add(&mut self, name: &str, color: &str) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("tag name is empty".into());
        }
        if let Some(t) = self.tags.iter().find(|t| t.name.eq_ignore_ascii_case(name)) {
            return Ok(t.key.clone());
        }
        let base = keyword_for_name(name);
        let mut key = base.clone();
        let mut n = 2;
        while self.get(&key).is_some() {
            key = format!("{base}{n}");
            n += 1;
        }
        self.tags.push(TagDef {
            key: key.clone(),
            name: name.to_string(),
            color: normalize_color(color).unwrap_or_else(|| UNDEFINED_TAG_COLOR.into()),
        });
        Ok(key)
    }

    /// Remove the definition for `key`. Messages keep the keyword (as
    /// in Thunderbird, deleting a tag does not rewrite mail); it then
    /// shows as an undefined keyword.
    pub fn remove(&mut self, key: &str) -> bool {
        let before = self.tags.len();
        self.tags.retain(|t| !t.key.eq_ignore_ascii_case(key));
        self.tags.len() != before
    }
}

/// `#rgb`/`#rrggbb` (with or without `#`) to lowercase `#rrggbb`.
pub fn normalize_color(s: &str) -> Option<String> {
    let h = s.trim().trim_start_matches('#');
    if !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match h.len() {
        6 => Some(format!("#{}", h.to_ascii_lowercase())),
        3 => Some(format!(
            "#{}",
            h.chars()
                .flat_map(|c| [c, c])
                .collect::<String>()
                .to_ascii_lowercase()
        )),
        _ => None,
    }
}

/// `#rrggbb` to 0xRRGGBB.
pub fn color_rgb(s: &str) -> Option<u32> {
    let n = normalize_color(s)?;
    u32::from_str_radix(&n[1..], 16).ok()
}

/// IMAP keyword for a new tag name (Thunderbird lowercases the name
/// and replaces characters that are not legal in an IMAP atom). Only
/// ASCII letters, digits and `$-_.` are kept; anything else becomes
/// `_`.
pub fn keyword_for_name(name: &str) -> String {
    let k: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '$' | '-' | '_' | '.') {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if k.is_empty() {
        "_".into()
    } else {
        k
    }
}

/// True when `kw` is a legal IMAP flag keyword (an atom, not a
/// `\System` flag).
pub fn is_valid_keyword(kw: &str) -> bool {
    !kw.is_empty()
        && kw.len() <= 255
        && kw.bytes().all(|b| {
            b.is_ascii_graphic()
                && !matches!(b, b'(' | b')' | b'{' | b'%' | b'*' | b'"' | b'\\' | b']')
        })
}

/// Server keywords that carry client state rather than user tags;
/// never shown as tags or synced as tags.
pub fn is_system_keyword(kw: &str) -> bool {
    const SYSTEM: &[&str] = &[
        "$forwarded",
        "forwarded",
        "$mdnsent",
        "$junk",
        "$notjunk",
        "junk",
        "nonjunk",
        "notjunk",
        "$phishing",
        "$notphishing",
        "$submitpending",
        "$submitted",
        "$hasattachment",
        "$hasnoattachment",
        "$important",
        "old",
        "$recent",
    ];
    let lower = kw.to_ascii_lowercase();
    SYSTEM.contains(&lower.as_str())
        || lower.starts_with("$autojunk")
        || lower.starts_with("$autoham")
}

/// Keywords from a server FLAGS list that count as tags.
pub fn tag_keywords<'a, I: IntoIterator<Item = &'a str>>(flags: I) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for f in flags {
        if f.starts_with('\\') || !is_valid_keyword(f) || is_system_keyword(f) {
            continue;
        }
        if !out.iter().any(|o| o.eq_ignore_ascii_case(f)) {
            out.push(f.to_string());
        }
    }
    out
}

/// Normalized tag list: valid, de-duplicated (case-insensitive), sorted.
pub fn normalize_tags<S: AsRef<str>>(tags: &[S]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let t = t.as_ref().trim();
        if is_valid_keyword(t) && !out.iter().any(|o| o.eq_ignore_ascii_case(t)) {
            out.push(t.to_string());
        }
    }
    out.sort_by_key(|a| a.to_ascii_lowercase());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_thunderbird() {
        let t = TagSet::default();
        assert_eq!(t.display_name("$label1"), "Important");
        assert_eq!(t.display_name("$LABEL4"), "To Do");
        assert_eq!(t.display_name("custom"), "custom");
        assert_eq!(t.color("custom"), UNDEFINED_TAG_COLOR);
    }

    #[test]
    fn resolve_name_or_key() {
        let t = TagSet::default();
        assert_eq!(t.resolve("to do"), "$label4");
        assert_eq!(t.resolve("$label2"), "$label2");
        assert_eq!(t.resolve("Project X"), "project_x");
    }

    #[test]
    fn add_dedups_and_suffixes() {
        let mut t = TagSet::default();
        let k = t.add("Project X", "#0a0").unwrap();
        assert_eq!(k, "project_x");
        assert_eq!(t.get(&k).unwrap().color, "#00aa00");
        assert_eq!(t.add("project x", "#fff").unwrap(), "project_x");
        assert_eq!(t.add("Project_X", "#fff").unwrap(), "project_x2");
        assert!(t.add("  ", "#fff").is_err());
        assert!(t.remove("project_x"));
        assert!(t.get("project_x").is_none());
    }

    #[test]
    fn keyword_rules() {
        assert_eq!(keyword_for_name("Zażółć (1)"), "za______1_");
        assert!(is_valid_keyword("$label1"));
        assert!(!is_valid_keyword("\\Seen"));
        assert!(!is_valid_keyword("a b"));
        assert!(!is_valid_keyword(""));
    }

    #[test]
    fn tag_keywords_skip_system() {
        let kws = tag_keywords(["\\Seen", "$label1", "$Forwarded", "NonJunk", "work", "WORK"]);
        assert_eq!(kws, vec!["$label1".to_string(), "work".to_string()]);
    }

    #[test]
    fn normalize() {
        assert_eq!(
            normalize_tags(&["b", "A", "a", "bad tag", ""]),
            vec!["A".to_string(), "b".to_string()]
        );
        assert_eq!(normalize_color("ABC").as_deref(), Some("#aabbcc"));
        assert_eq!(normalize_color("#12345g"), None);
        assert_eq!(color_rgb("#ff9900"), Some(0xff9900));
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rustbird-tags-{}", std::process::id()));
        let mut t = TagSet::default();
        t.add("Receipts", "#123456").unwrap();
        t.save(&dir).unwrap();
        assert_eq!(TagSet::load(&dir), t);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
