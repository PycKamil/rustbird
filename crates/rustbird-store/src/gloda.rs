// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's mailnews/db/gloda
// (Gloda global search index) (MPL-2.0); see NOTICE.

//! Gloda-style persistent full-text index (`mailnews/db/gloda`):
//! an SQLite FTS5 external-content index over subject/sender/body plus
//! the listing metadata needed to answer a search without reopening the
//! Parquet folders. Stored as `<profile>/gloda.sqlite3`.
//!
//! Reconciled incrementally by `(folder,key,size,mtime)` from the store's
//! Parquet fingerprints, then used to answer searches. Every candidate is
//! verified with the exact `SearchQuery` matcher, so results stay correct
//! even where FTS tokenization differs. Any index failure or stale folder
//! falls back to the plain Parquet scan.

use rusqlite::{params, Connection, OptionalExtension};
use rustbird_core::{format_addresses, Flags, Message, MessageMeta, SearchQuery, SearchTerm};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::{Store, StoreError, StoreResult};

impl From<rusqlite::Error> for crate::StoreError {
    fn from(e: rusqlite::Error) -> Self {
        crate::StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            e.to_string(),
        ))
    }
}

const SCHEMA_VERSION: &str = "2";

pub(crate) struct Gloda {
    conn: Connection,
}

#[derive(Clone, PartialEq)]
struct Entry {
    folder: String,
    key: String,
    size: i64,
    mtime: i64,
    flags: i64,
}

impl Gloda {
    pub fn open(db_path: &Path) -> StoreResult<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        let _ = conn.busy_timeout(Duration::from_secs(5));
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS gloda_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        let existing: Option<String> = conn
            .query_row(
                "SELECT value FROM gloda_meta WHERE key='schema'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if existing.as_deref() != Some(SCHEMA_VERSION) {
            // Older index layout: rebuild lazily from the store. Dropping
            // the tables is cheap; the Parquet folders remain the source of
            // truth and are reindexed in the background.
            conn.execute_batch(
                "DROP TABLE IF EXISTS gloda;
                 DROP TABLE IF EXISTS msgtext;
                 DROP TABLE IF EXISTS msgmeta;
                 DROP TABLE IF EXISTS gloda_state;
                 DELETE FROM gloda_meta;
                 CREATE TABLE msgtext(
                   id INTEGER PRIMARY KEY,
                   folder TEXT NOT NULL,
                   key TEXT NOT NULL,
                   subject TEXT NOT NULL DEFAULT '',
                   sender TEXT NOT NULL DEFAULT '',
                   body TEXT NOT NULL DEFAULT '',
                   from_addr TEXT NOT NULL DEFAULT '',
                   to_addr TEXT NOT NULL DEFAULT '',
                   cc_addr TEXT NOT NULL DEFAULT '',
                   size INTEGER NOT NULL DEFAULT 0,
                   date INTEGER,
                   internal_date INTEGER,
                   message_id TEXT,
                   flags INTEGER NOT NULL DEFAULT 0,
                   has_attachments INTEGER NOT NULL DEFAULT 0);
                 CREATE UNIQUE INDEX msgtext_folder_key ON msgtext(folder, key);
                 CREATE TABLE msgmeta(id INTEGER PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL);
                 CREATE VIRTUAL TABLE gloda USING fts5(
                   subject, sender, body, content='msgtext', content_rowid='id');
                 CREATE TABLE gloda_state(
                   folder TEXT PRIMARY KEY, len INTEGER NOT NULL,
                   secs INTEGER NOT NULL, nanos INTEGER NOT NULL);
                 INSERT INTO gloda_meta(key, value) VALUES('schema', '2');",
            )?;
        }
        Ok(Gloda { conn })
    }

    /// True when the index for `folder` matches that Parquet file's current
    /// size/mtime, i.e. reconcile can be skipped entirely.
    pub(crate) fn is_fresh(&self, store: &Store, folder: &str) -> bool {
        let Some((len, secs, nanos)) = store.gloda_fingerprint(folder) else {
            return false;
        };
        self.conn
            .query_row(
                "SELECT 1 FROM gloda_state WHERE folder=?1 AND len=?2 AND secs=?3 AND nanos=?4",
                params![folder, len, secs, nanos],
                |_| Ok(()),
            )
            .is_ok()
    }

    fn indexed_entries(&self, folder: Option<&str>) -> StoreResult<Vec<(i64, Entry)>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.id, m.folder, m.key, COALESCE(g.size, 0), COALESCE(g.mtime, 0), m.flags \
             FROM msgtext m LEFT JOIN msgmeta g ON g.id = m.id \
             WHERE (?1 IS NULL OR m.folder = ?1)",
        )?;
        let rows = stmt.query_map(params![folder], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                Entry {
                    folder: r.get(1)?,
                    key: r.get(2)?,
                    size: r.get(3)?,
                    mtime: r.get(4)?,
                    flags: r.get(5)?,
                },
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn delete_msg(tx: &Connection, id: i64) -> StoreResult<()> {
        let (subject, sender, body): (String, String, String) = tx.query_row(
            "SELECT subject, sender, body FROM msgtext WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        tx.execute(
            "INSERT INTO gloda(gloda, rowid, subject, sender, body) VALUES('delete', ?1, ?2, ?3, ?4)",
            params![id, subject, sender, body],
        )?;
        tx.execute("DELETE FROM msgtext WHERE id=?1", params![id])?;
        tx.execute("DELETE FROM msgmeta WHERE id=?1", params![id])?;
        Ok(())
    }

    fn insert_msg(tx: &Connection, e: &Entry, bytes: &[u8]) -> StoreResult<()> {
        let msg = rustbird_mime::parse_message_lazy_attachments(bytes);
        let from_addr = format_addresses(&msg.from);
        let to_addr = format_addresses(&msg.to);
        let cc_addr = format_addresses(&msg.cc);
        let mut sender = from_addr.clone();
        if !to_addr.is_empty() {
            sender.push(' ');
            sender.push_str(&to_addr);
        }
        if !cc_addr.is_empty() {
            sender.push(' ');
            sender.push_str(&cc_addr);
        }
        let has_attachments = !msg.attachments.is_empty();
        let internal_date = msg.internal_date.unwrap_or(e.mtime);
        tx.execute(
            "INSERT INTO msgtext(folder, key, subject, sender, body, from_addr, to_addr, \
             cc_addr, size, date, internal_date, message_id, flags, has_attachments) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                &e.folder,
                &e.key,
                &msg.subject,
                &sender,
                &msg.text_body,
                &from_addr,
                &to_addr,
                &cc_addr,
                e.size,
                msg.date,
                internal_date,
                &msg.message_id,
                e.flags,
                if has_attachments { 1i64 } else { 0i64 },
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO gloda(rowid, subject, sender, body) VALUES(?1, ?2, ?3, ?4)",
            params![id, &msg.subject, &sender, &msg.text_body],
        )?;
        tx.execute(
            "INSERT INTO msgmeta(id, size, mtime) VALUES(?1, ?2, ?3)",
            params![id, e.size, e.mtime],
        )?;
        Ok(())
    }

    /// Bring the index in line with the store (one folder, or all).
    ///
    /// Each folder's Parquet file is read once (never once per message),
    /// and unchanged folders are skipped via their size/mtime fingerprint.
    pub(crate) fn reconcile(&mut self, store: &Store, folder: Option<&str>) -> StoreResult<()> {
        let folders: Vec<String> = match folder {
            Some(f) => vec![f.to_string()],
            None => store.list_folders()?,
        };
        for f in folders {
            if !self.is_fresh(store, &f) {
                if let Err(e) = self.reconcile_folder(store, &f) {
                    // A folder may have been removed between listing and
                    // reading; skip it rather than aborting the whole pass.
                    if matches!(e, StoreError::NotFound(_)) {
                        let _ = self
                            .conn
                            .execute("DELETE FROM gloda_state WHERE folder=?1", params![f]);
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    fn reconcile_folder(&mut self, store: &Store, folder: &str) -> StoreResult<()> {
        let fp = store.gloda_fingerprint(folder);
        let rows = store.read_rows(folder)?;
        let mut raw_by_key: HashMap<&str, &[u8]> = HashMap::with_capacity(rows.len());
        let mut current: Vec<Entry> = Vec::with_capacity(rows.len());
        for r in &rows {
            raw_by_key.insert(r.key.as_str(), r.raw.as_slice());
            current.push(Entry {
                folder: folder.to_string(),
                key: r.key.clone(),
                size: r.raw.len() as i64,
                mtime: r.date,
                flags: r.flags.0 as i64,
            });
        }
        let indexed = self.indexed_entries(Some(folder))?;
        let indexed_keys: HashSet<&str> = indexed.iter().map(|(_, e)| e.key.as_str()).collect();

        let mut removed: Vec<i64> = Vec::new();
        let mut changed: Vec<(i64, &Entry)> = Vec::new();
        let mut flag_updates: Vec<(i64, &Entry)> = Vec::new();
        for (id, e) in &indexed {
            match current.iter().find(|c| c.key == e.key) {
                None => removed.push(*id),
                Some(cur) if cur.size != e.size || cur.mtime != e.mtime => {
                    changed.push((*id, cur))
                }
                Some(cur) if cur.flags != e.flags => flag_updates.push((*id, cur)),
                Some(_) => {}
            }
        }
        let added: Vec<&Entry> = current
            .iter()
            .filter(|e| !indexed_keys.contains(e.key.as_str()))
            .collect();

        let tx = self.conn.transaction()?;
        for (id, _) in &changed {
            Self::delete_msg(&tx, *id)?;
        }
        for id in &removed {
            Self::delete_msg(&tx, *id)?;
        }
        for (_, cur) in &changed {
            if let Some(raw) = raw_by_key.get(cur.key.as_str()) {
                Self::insert_msg(&tx, cur, raw)?;
            }
        }
        for e in &added {
            if let Some(raw) = raw_by_key.get(e.key.as_str()) {
                Self::insert_msg(&tx, e, raw)?;
            }
        }
        for (id, cur) in &flag_updates {
            tx.execute(
                "UPDATE msgtext SET flags=?1 WHERE id=?2",
                params![cur.flags, *id],
            )?;
        }
        if let Some((len, secs, nanos)) = fp {
            tx.execute(
                "INSERT INTO gloda_state(folder, len, secs, nanos) VALUES(?1, ?2, ?3, ?4) \
                 ON CONFLICT(folder) DO UPDATE SET len=excluded.len, secs=excluded.secs, nanos=excluded.nanos",
                params![folder, len, secs, nanos],
            )?;
        } else {
            tx.execute("DELETE FROM gloda_state WHERE folder=?1", params![folder])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Update a message's flags in an already-fresh folder index without
    /// re-reading the Parquet file, keeping the folder fingerprint fresh.
    pub(crate) fn update_folder_flags(
        &mut self,
        store: &Store,
        folder: &str,
        key: &str,
        flags: Flags,
    ) -> StoreResult<()> {
        let changed = self.conn.execute(
            "UPDATE msgtext SET flags=?1 WHERE folder=?2 AND key=?3",
            params![flags.0 as i64, folder, key],
        )?;
        if changed > 0 {
            if let Some((len, secs, nanos)) = store.gloda_fingerprint(folder) {
                self.conn.execute(
                    "INSERT INTO gloda_state(folder, len, secs, nanos) VALUES(?1, ?2, ?3, ?4) \
                     ON CONFLICT(folder) DO UPDATE SET len=excluded.len, secs=excluded.secs, nanos=excluded.nanos",
                    params![folder, len, secs, nanos],
                )?;
            }
        }
        Ok(())
    }

    /// Delete a folder's index entries and freshness marker (used when the
    /// folder itself is removed from the store).
    pub(crate) fn forget_folder(&mut self, folder: &str) -> StoreResult<()> {
        let tx = self.conn.transaction()?;
        let indexed = {
            let mut stmt = tx.prepare("SELECT id FROM msgtext WHERE folder=?1")?;
            let rows = stmt.query_map(params![folder], |r| r.get::<_, i64>(0))?;
            let mut ids = Vec::new();
            for r in rows {
                ids.push(r?);
            }
            ids
        };
        for id in indexed {
            Self::delete_msg(&tx, id)?;
        }
        tx.execute("DELETE FROM gloda_state WHERE folder=?1", params![folder])?;
        tx.commit()?;
        Ok(())
    }

    fn fts_expression(q: &SearchQuery) -> Option<Option<String>> {
        let mut parts: Vec<String> = Vec::new();
        for t in &q.terms {
            let text = match t {
                SearchTerm::Text(s)
                | SearchTerm::From(s)
                | SearchTerm::To(s)
                | SearchTerm::Subject(s) => s,
                SearchTerm::Regex(_)
                | SearchTerm::FromRegex(_)
                | SearchTerm::ToRegex(_) => return None,
                _ => continue,
            };
            if text.trim().is_empty() {
                continue;
            }
            // A short substring cannot be narrowed by token-prefix FTS;
            // fall back to the exact Parquet scan for those queries.
            if !text.chars().any(|c| c.is_alphanumeric()) {
                return None;
            }
            if text.chars().filter(|c| c.is_alphanumeric()).count() < 2 {
                return None;
            }
            // Default unicode61 FTS matches whole tokens / prefixes. Use
            // every alphanumeric token of the term as a prefix AND; this is
            // a superset of the exact `contains_ci` verification below for
            // word-shaped terms, and avoids indexing giant trigram tables.
            let mut tokens = text
                .split(|c: char| !c.is_alphanumeric())
                .filter(|tok| !tok.is_empty())
                .map(|tok| tok.to_lowercase())
                .collect::<Vec<_>>();
            if tokens.is_empty() {
                return None;
            }
            // Short tokens (1-2 chars) are not useful FTS narrowers; if the
            // whole term is short, fall back to the exact scan.
            if tokens.iter().all(|t| t.chars().count() < 2) {
                return None;
            }
            tokens.retain(|t| t.chars().count() >= 2);
            for tok in tokens {
                parts.push(format!("\"{}\"*", tok.replace('"', "\"\"")));
            }
        }
        if parts.is_empty() {
            Some(None)
        } else {
            Some(Some(parts.join(" AND ")))
        }
    }

    /// Search one fresh folder using only the index. Returns `None` when
    /// the query needs a feature the FTS index cannot narrow (regex/short
    /// terms), so the caller falls back to the Parquet scan.
    pub(crate) fn search_folder(
        &self,
        folder: &str,
        q: &SearchQuery,
        tags: &HashMap<String, Vec<String>>,
        cap: usize,
        cancel: Option<&AtomicBool>,
    ) -> Option<StoreResult<(Vec<MessageMeta>, bool)>> {
        let fts = Self::fts_expression(q)?;
        Some(self.search_folder_inner(folder, q, tags, fts.as_deref(), cap, cancel))
    }

    fn search_folder_inner(
        &self,
        folder: &str,
        q: &SearchQuery,
        tags: &HashMap<String, Vec<String>>,
        fts: Option<&str>,
        cap: usize,
        cancel: Option<&AtomicBool>,
    ) -> StoreResult<(Vec<MessageMeta>, bool)> {
        let mut out = Vec::new();
        let mut truncated = false;
        let mut filter_sql = String::new();
        let mut filter_vals: Vec<i64> = Vec::new();
        for t in &q.terms {
            match t {
                SearchTerm::Before(ts) => {
                    filter_sql.push_str(" AND COALESCE(m.date, m.internal_date, 0) < ?");
                    filter_vals.push(*ts);
                }
                SearchTerm::After(ts) => {
                    filter_sql.push_str(" AND COALESCE(m.date, m.internal_date, 0) >= ?");
                    filter_vals.push(*ts);
                }
                SearchTerm::HasAttachment => {
                    filter_sql.push_str(" AND m.has_attachments != 0");
                }
                SearchTerm::Unread => {
                    filter_sql.push_str(" AND (m.flags & 1) = 0");
                }
                SearchTerm::Read => {
                    filter_sql.push_str(" AND (m.flags & 1) != 0");
                }
                SearchTerm::Flagged => {
                    filter_sql.push_str(" AND (m.flags & 4) != 0");
                }
                SearchTerm::Deleted => {
                    filter_sql.push_str(" AND (m.flags & 8) != 0");
                }
                _ => {}
            }
        }
        let mut sql = String::from(
            "SELECT m.key, m.folder, m.flags, m.size, m.date, m.internal_date, m.message_id, \
             m.from_addr, m.to_addr, m.cc_addr, m.subject, m.body, m.has_attachments \
             FROM msgtext m",
        );
        if fts.is_some() {
            sql.push_str(" JOIN gloda ON gloda.rowid = m.id");
        }
        sql.push_str(" WHERE m.folder = ?");
        if fts.is_some() {
            sql.push_str(" AND gloda MATCH ?");
        }
        sql.push_str(&filter_sql);
        sql.push_str(" ORDER BY COALESCE(m.date, m.internal_date, 0) DESC");

        let mut stmt = self.conn.prepare(&sql)?;
        let mut bind: Vec<rusqlite::types::Value> = Vec::new();
        bind.push(rusqlite::types::Value::Text(folder.to_string()));
        if let Some(expr) = fts {
            bind.push(rusqlite::types::Value::Text(expr.to_string()));
        }
        for v in &filter_vals {
            bind.push(rusqlite::types::Value::Integer(*v));
        }
        let param_refs: Vec<&dyn rusqlite::ToSql> =
            bind.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let mut rows = stmt.query(param_refs.as_slice())?;
        while let Some(row) = rows.next()? {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                truncated = true;
                break;
            }
            if out.len() >= cap {
                truncated = true;
                break;
            }
            let key: String = row.get(0)?;
            let msg_folder: String = row.get(1)?;
            let flags: i64 = row.get(2)?;
            let size: i64 = row.get(3)?;
            let date: Option<i64> = row.get(4)?;
            let internal_date: Option<i64> = row.get(5)?;
            let message_id: Option<String> = row.get(6)?;
            let from_addr: String = row.get(7)?;
            let to_addr: String = row.get(8)?;
            let cc_addr: String = row.get(9)?;
            let subject: String = row.get(10)?;
            let body: String = row.get(11)?;
            let has_attachments: i64 = row.get(12)?;
            let msg_tags = tags.get(&key).cloned().unwrap_or_default();
            let mut view = Message {
                id: key.clone(),
                folder: msg_folder.clone(),
                flags: Flags(flags as u32),
                size: size.max(0) as u64,
                internal_date,
                message_id,
                from: rustbird_mime::parse_address_list(&from_addr),
                to: rustbird_mime::parse_address_list(&to_addr),
                cc: rustbird_mime::parse_address_list(&cc_addr),
                subject,
                date,
                text_body: body,
                tags: msg_tags,
                ..Default::default()
            };
            if has_attachments != 0 {
                view.attachments.push(rustbird_core::Attachment {
                    filename: None,
                    content_type: "application/octet-stream".into(),
                    data: Vec::new(),
                    content_id: None,
                    decoded_size: None,
                    part_index: None,
                });
            }
            if !q.matches_message(&view) {
                continue;
            }
            let mut meta = view.meta();
            meta.folder = std::sync::Arc::from(folder);
            meta.id = key;
            meta.tags = view.tags.clone();
            if meta.internal_date.is_none() {
                meta.internal_date = internal_date;
            }
            out.push(meta);
        }
        Ok((out, truncated))
    }
}

/// Mark one folder stale in the index (after a non-flag write), so the
/// next reconcile refreshes it and interactive search falls back safely.
pub(crate) fn invalidate_folder_state(db_path: &Path, folder: &str) {
    if !db_path.is_file() {
        return;
    }
    if let Ok(g) = Gloda::open(db_path) {
        let _ = g
            .conn
            .execute("DELETE FROM gloda_state WHERE folder=?1", params![folder]);
    }
}

pub(crate) fn gloda_db_path(store_root: &Path) -> PathBuf {
    // Production roots are `<profile>/Mail`; keep the DB in the profile.
    // Test roots are arbitrary dirs - keep the DB inside the root then.
    let named_mail = store_root.file_name().is_some_and(|n| n == "Mail");
    match named_mail.then(|| store_root.parent()).flatten() {
        Some(p) => p.join("gloda.sqlite3"),
        None => store_root.join("gloda.sqlite3"),
    }
}
