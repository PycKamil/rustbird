// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's message threading
// (nsMsgDatabase thread building with mail.strict_threading) (MPL-2.0);
// see NOTICE.

//! Conversation threads for a folder listing.
//!
//! Threads are built from `References:` / `In-Reply-To:` only, like
//! Thunderbird's default strict threading; subjects are never matched.
//! A reply whose parent is not in the listing attaches to its nearest
//! ancestor that is. Replies with no ancestor present at all but the
//! same thread origin (first `References:` id) are grouped under the
//! oldest of them, so a conversation whose first message was deleted
//! still reads as one thread.

use crate::MessageMeta;
use std::collections::HashMap;

/// Ancestor ids for a message, oldest first and parent last, from the
/// raw `References:` and `In-Reply-To:` header values. Angle brackets
/// are stripped; an `In-Reply-To` missing from `References` is appended.
pub fn thread_references(references: Option<&str>, in_reply_to: Option<&str>) -> Vec<String> {
    let mut out = msg_ids(references.unwrap_or(""));
    if let Some(parent) = msg_ids(in_reply_to.unwrap_or("")).into_iter().next() {
        if out.last() != Some(&parent) {
            out.retain(|r| r != &parent);
            out.push(parent);
        }
    }
    out
}

/// `<id>` tokens in a header value. A value without brackets that looks
/// like a single id (`local@domain`) is accepted as-is.
fn msg_ids(v: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = v;
    while let Some(start) = rest.find('<') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('>') else { break };
        let id = after[..end].trim();
        if !id.is_empty() && !out.iter().any(|o: &String| o == id) {
            out.push(id.to_string());
        }
        rest = &after[end + 1..];
    }
    if out.is_empty() {
        let t = v.trim();
        if t.contains('@') && !t.contains(char::is_whitespace) {
            out.push(t.to_string());
        }
    }
    out
}

/// One message's place in a thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadMember {
    /// Index into the listing passed to [`build_threads`].
    pub index: usize,
    /// 0 for the thread root, 1 for its replies, and so on.
    pub depth: u16,
}

/// A conversation: its members in display order (root first, then a
/// depth-first walk with each message's replies oldest first).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thread {
    pub members: Vec<ThreadMember>,
    /// Date of the newest message (`effective_date`).
    pub latest: i64,
}

impl Thread {
    pub fn root(&self) -> usize {
        self.members[0].index
    }
}

/// Group a folder listing into threads, newest activity first. Every
/// message appears in exactly one thread; ties keep listing order.
pub fn build_threads(metas: &[MessageMeta]) -> Vec<Thread> {
    let n = metas.len();
    let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(n);
    for (i, m) in metas.iter().enumerate() {
        if let Some(id) = m.message_id.as_deref().filter(|s| !s.is_empty()) {
            by_id.entry(id).or_insert(i);
        }
    }

    // Parent: nearest ancestor present in the listing.
    let mut parent: Vec<Option<usize>> = metas
        .iter()
        .enumerate()
        .map(|(i, m)| {
            m.references
                .iter()
                .rev()
                .find_map(|r| by_id.get(r.as_str()).copied())
                .filter(|&p| p != i)
        })
        .collect();

    // Break reference loops (malformed or forged headers).
    for i in 0..n {
        let mut cur = parent[i];
        let mut steps = 0;
        while let Some(p) = cur {
            if p == i || steps > n {
                parent[i] = None;
                break;
            }
            cur = parent[p];
            steps += 1;
        }
    }

    // Orphaned replies sharing a thread origin hang off the oldest one.
    let mut anchor: HashMap<&str, usize> = HashMap::new();
    for i in 0..n {
        if parent[i].is_none() {
            if let Some(origin) = metas[i].references.first() {
                let e = anchor.entry(origin.as_str()).or_insert(i);
                if older(metas, i, *e) {
                    *e = i;
                }
            }
        }
    }
    for i in 0..n {
        if parent[i].is_none() {
            let origin = metas[i].references.first();
            if let Some(&a) = origin.and_then(|o| anchor.get(o.as_str())) {
                if a != i {
                    parent[i] = Some(a);
                }
            }
        }
    }

    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, p) in parent.iter().enumerate() {
        if let Some(p) = *p {
            children[p].push(i);
        }
    }
    for c in &mut children {
        c.sort_by(|&a, &b| {
            metas[a]
                .effective_date()
                .cmp(&metas[b].effective_date())
                .then(a.cmp(&b))
        });
    }

    let mut threads: Vec<(usize, Thread)> = Vec::new();
    for root in (0..n).filter(|&i| parent[i].is_none()) {
        let mut members = Vec::new();
        let mut latest = i64::MIN;
        let mut stack = vec![(root, 0u16)];
        while let Some((i, depth)) = stack.pop() {
            members.push(ThreadMember { index: i, depth });
            latest = latest.max(metas[i].effective_date());
            for &c in children[i].iter().rev() {
                stack.push((c, depth.saturating_add(1)));
            }
        }
        let first = members.iter().map(|m| m.index).min().unwrap_or(root);
        threads.push((first, Thread { members, latest }));
    }
    threads.sort_by(|(fa, a), (fb, b)| b.latest.cmp(&a.latest).then(fa.cmp(fb)));
    threads.into_iter().map(|(_, t)| t).collect()
}

fn older(metas: &[MessageMeta], a: usize, b: usize) -> bool {
    (metas[a].effective_date(), a) < (metas[b].effective_date(), b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(id: &str, date: i64, refs: &[&str]) -> MessageMeta {
        MessageMeta {
            id: id.into(),
            message_id: Some(format!("{}@x", id)),
            date: Some(date),
            references: refs.iter().map(|r| format!("{}@x", r)).collect(),
            ..Default::default()
        }
    }

    fn shape(metas: &[MessageMeta], threads: &[Thread]) -> Vec<Vec<(String, u16)>> {
        threads
            .iter()
            .map(|t| {
                t.members
                    .iter()
                    .map(|m| (metas[m.index].id.clone(), m.depth))
                    .collect()
            })
            .collect()
    }

    fn s(v: &[(&str, u16)]) -> Vec<(String, u16)> {
        v.iter().map(|(a, d)| (a.to_string(), *d)).collect()
    }

    #[test]
    fn parses_reference_headers() {
        assert_eq!(
            thread_references(Some("<a@x> <b@x>\r\n <c@x>"), Some("<c@x>")),
            vec!["a@x", "b@x", "c@x"]
        );
        // In-Reply-To not in References goes last; junk text is ignored.
        assert_eq!(
            thread_references(Some("<a@x>"), Some("Your message of Tue <p@x> (Jane)")),
            vec!["a@x", "p@x"]
        );
        assert_eq!(thread_references(None, Some("p@x")), vec!["p@x"]);
        assert!(thread_references(None, Some("not an id")).is_empty());
    }

    #[test]
    fn builds_nested_threads_newest_activity_first() {
        // Listing order is newest first, like the store's.
        let metas = vec![
            meta("r2", 50, &["a", "r1"]), // reply to r1
            meta("b", 40, &[]),           // standalone
            meta("r1", 30, &["a"]),       // reply to a
            meta("r3", 20, &["a"]),       // second reply to a
            meta("a", 10, &[]),
        ];
        let t = build_threads(&metas);
        assert_eq!(
            shape(&metas, &t),
            vec![
                s(&[("a", 0), ("r3", 1), ("r1", 1), ("r2", 2)]),
                s(&[("b", 0)]),
            ]
        );
        assert_eq!(t[0].latest, 50);
        assert_eq!(metas[t[0].root()].id, "a");
    }

    #[test]
    fn missing_parent_attaches_to_nearest_ancestor_or_groups_orphans() {
        let metas = vec![
            meta("c", 30, &["a", "b"]), // b missing → parent a
            meta("d", 25, &["z", "y"]), // whole ancestry missing
            meta("e", 20, &["z"]),
            meta("a", 10, &[]),
        ];
        let t = build_threads(&metas);
        assert_eq!(
            shape(&metas, &t),
            vec![s(&[("a", 0), ("c", 1)]), s(&[("e", 0), ("d", 1)])]
        );
    }

    #[test]
    fn reference_loops_do_not_hang_or_drop_messages() {
        let metas = vec![meta("a", 2, &["b"]), meta("b", 1, &["a"])];
        let t = build_threads(&metas);
        let total: usize = t.iter().map(|t| t.members.len()).sum();
        assert_eq!(total, 2);
    }
}
