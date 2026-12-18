// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's threaded thread pane
// (View › Threads, expand/collapse with → / ←) (MPL-2.0); see NOTICE.

//! Threaded message list: which listing rows are visible given the
//! folder's threads (`rustbird_core::threads`) and which threads are
//! expanded. A collapsed thread shows its root message, with a reply
//! count and the newest date; expanding it lists the replies indented
//! under it. Search results are always flat.

use super::*;
use rustbird_core::threads::{build_threads, Thread};

/// One visible row of the message list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ListRow {
    /// Index into `metas`.
    pub meta: usize,
    /// Reply depth inside its thread (0 = root or flat list).
    pub depth: u16,
    /// Set on the root row of a thread with replies: index into `threads`.
    pub thread: Option<usize>,
}

/// Thread facts shown on a thread's root row.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ThreadBadge {
    pub thread: usize,
    pub count: usize,
    pub unread: usize,
    /// Newest message date in the thread.
    pub latest: i64,
    pub expanded: bool,
}

/// Indent per reply level, and the deepest level that still indents.
pub(crate) const THREAD_INDENT: f32 = 14.0;
pub(crate) const THREAD_MAX_INDENT: u16 = 3;

impl RustbirdApp {
    fn threading_active(&self) -> bool {
        self.settings.threaded && self.search.trim().is_empty()
    }

    /// Rebuild threads for the current listing, then the visible rows.
    pub(crate) fn rebuild_threads(&mut self) {
        self.threads.clear();
        self.thread_of.clear();
        if self.threading_active() {
            self.threads = build_threads(&self.metas);
            self.thread_of = vec![0; self.metas.len()];
            for (t, th) in self.threads.iter().enumerate() {
                for m in &th.members {
                    self.thread_of[m.index] = t;
                }
            }
        }
        self.rebuild_rows();
    }

    pub(crate) fn rebuild_rows(&mut self) {
        self.rows.clear();
        if self.threads.is_empty() {
            self.rows.extend((0..self.metas.len()).map(|i| ListRow {
                meta: i,
                depth: 0,
                thread: None,
            }));
            return;
        }
        for (t, th) in self.threads.iter().enumerate() {
            let root = th.root();
            let multi = th.members.len() > 1;
            self.rows.push(ListRow {
                meta: root,
                depth: 0,
                thread: multi.then_some(t),
            });
            if multi && self.expanded_threads.contains(&self.metas[root].id) {
                self.rows.extend(th.members[1..].iter().map(|m| ListRow {
                    meta: m.index,
                    depth: m.depth,
                    thread: None,
                }));
            }
        }
    }

    fn thread_for_id(&self, id: &str) -> Option<usize> {
        if self.threads.is_empty() {
            return None;
        }
        let i = self.metas.iter().position(|m| m.id == id)?;
        self.thread_of.get(i).copied()
    }

    pub(crate) fn thread_expanded(&self, t: usize) -> bool {
        self.threads
            .get(t)
            .is_some_and(|th| self.expanded_threads.contains(&self.metas[th.root()].id))
    }

    /// Expand the thread holding the selected message if it is hidden
    /// inside a collapsed one (selection from outside the list).
    pub(crate) fn reveal_selected(&mut self) {
        let Some(id) = self.selected_id.clone() else {
            return;
        };
        if self.rows.iter().any(|r| self.metas[r.meta].id == id) {
            return;
        }
        if let Some(t) = self.thread_for_id(&id) {
            self.set_thread_expanded(t, true);
        }
    }

    /// Expand or collapse thread `t`. Collapsing moves a selection that
    /// was on one of its replies to the root, so it stays visible.
    pub(crate) fn set_thread_expanded(&mut self, t: usize, expanded: bool) {
        let Some(th) = self.threads.get(t) else {
            return;
        };
        let root_id = self.metas[th.root()].id.clone();
        if expanded {
            self.expanded_threads.insert(root_id);
        } else {
            let selected_inside = self.selected_id.as_deref().is_some_and(|sel| {
                th.members[1..]
                    .iter()
                    .any(|m| self.metas[m.index].id == sel)
            });
            self.expanded_threads.remove(&root_id);
            if selected_inside {
                self.select_message(&root_id.clone());
            }
        }
        self.rebuild_rows();
    }

    pub(crate) fn toggle_thread(&mut self, t: usize) {
        let open = self.thread_expanded(t);
        self.set_thread_expanded(t, !open);
    }

    pub(crate) fn set_all_threads_expanded(&mut self, expanded: bool) {
        if expanded {
            for th in &self.threads {
                if th.members.len() > 1 {
                    self.expanded_threads
                        .insert(self.metas[th.root()].id.clone());
                }
            }
            self.rebuild_rows();
        } else {
            let root = self
                .selected_id
                .as_deref()
                .and_then(|id| self.thread_for_id(id))
                .map(|t| self.metas[self.threads[t].root()].id.clone());
            self.expanded_threads.clear();
            self.rebuild_rows();
            if let Some(root) = root {
                if self.selected_id.as_deref() != Some(root.as_str()) {
                    self.select_message(&root);
                }
            }
        }
    }

    pub(crate) fn toggle_threaded(&mut self) {
        self.settings.threaded = !self.settings.threaded;
        self.save_settings();
        self.rebuild_threads();
        self.reveal_selected();
    }

    /// → / ← in the list: expand the selected thread, or collapse the
    /// thread around the selection. Returns true when it acted.
    pub(crate) fn thread_key(&mut self, expand: bool) -> bool {
        let Some(id) = self.selected_id.clone() else {
            return false;
        };
        let Some(t) = self.thread_for_id(&id) else {
            return false;
        };
        if self.threads[t].members.len() < 2 || self.thread_expanded(t) == expand {
            return false;
        }
        self.set_thread_expanded(t, expand);
        true
    }

    /// Keep the selected row in view after rows were added or removed.
    pub(crate) fn scroll_to_selected(&mut self) {
        let Some(id) = self.selected_id.as_deref() else {
            return;
        };
        if let Some(i) = self.rows.iter().position(|r| self.metas[r.meta].id == id) {
            self.list_scroll
                .scroll_to_item(i, gpui::ScrollStrategy::Nearest);
        }
    }

    /// Badge for a row that is the root of a thread with replies.
    pub(crate) fn thread_badge(&self, row: ListRow) -> Option<ThreadBadge> {
        let t = row.thread?;
        let th: &Thread = &self.threads[t];
        Some(ThreadBadge {
            thread: t,
            count: th.members.len(),
            unread: th
                .members
                .iter()
                .filter(|m| self.metas[m.index].is_unread())
                .count(),
            latest: th.latest,
            expanded: self.thread_expanded(t),
        })
    }
}
