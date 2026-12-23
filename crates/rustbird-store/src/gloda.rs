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
use rustbird_core::secure;
use rustbird_core::{format_addresses, Flags, Message, MessageMeta, SearchQuery, SearchTerm};
use std::collections::HashMap;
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

const SCHEMA_VERSION: &str = "4";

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
             PRAGMA secure_delete=ON;
             CREATE TABLE IF NOT EXISTS gloda_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        let existing: Option<String> = conn
            .query_row("SELECT value FROM gloda_meta WHERE key='schema'", [], |r| {
                r.get(0)
            })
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
                   subject BLOB NOT NULL,
                   sender BLOB NOT NULL,
                   body BLOB NOT NULL,
                   from_addr BLOB NOT NULL,
                   to_addr BLOB NOT NULL,
                   cc_addr BLOB NOT NULL,
                   size INTEGER NOT NULL DEFAULT 0,
                   date INTEGER,
                   internal_date INTEGER,
                   message_id BLOB,
                   flags INTEGER NOT NULL DEFAULT 0,
                   has_attachments INTEGER NOT NULL DEFAULT 0);
                 CREATE UNIQUE INDEX msgtext_folder_key ON msgtext(folder, key);
                 CREATE TABLE msgmeta(id INTEGER PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL);
                 CREATE TABLE gloda_state(
                   folder TEXT PRIMARY KEY, len INTEGER NOT NULL,
                   secs INTEGER NOT NULL, nanos INTEGER NOT NULL);
                 INSERT INTO gloda_meta(key, value) VALUES('schema', '4');
                 VACUUM;
                 PRAGMA wal_checkpoint(TRUNCATE);",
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
        tx.execute("DELETE FROM msgtext WHERE id=?1", params![id])?;
        tx.execute("DELETE FROM msgmeta WHERE id=?1", params![id])?;
        Ok(())
    }

    fn encrypt_field(store: &Store, text: &str) -> StoreResult<Vec<u8>> {
        Ok(secure::seal_vault(&store.current_key(), text.as_bytes())?)
    }

    fn decrypt_field(store: &Store, data: Vec<u8>) -> StoreResult<String> {
        let plain = if secure::is_vault_data(&data) {
            secure::open_vault(&store.current_key(), &data)?
        } else {
            data
        };
        String::from_utf8(plain).map_err(|_| StoreError::Invalid("gloda field is not UTF-8".into()))
    }

    fn insert_msg(tx: &Connection, store: &Store, e: &Entry, bytes: &[u8]) -> StoreResult<()> {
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
        let subject_enc = Self::encrypt_field(store, &msg.subject)?;
        let sender_enc = Self::encrypt_field(store, &sender)?;
        let body_enc = Self::encrypt_field(store, &msg.text_body)?;
        let from_enc = Self::encrypt_field(store, &from_addr)?;
        let to_enc = Self::encrypt_field(store, &to_addr)?;
        let cc_enc = Self::encrypt_field(store, &cc_addr)?;
        let mid_enc = match &msg.message_id {
            Some(mid) => Some(Self::encrypt_field(store, mid)?),
            None => None,
        };
        tx.execute(
            "INSERT INTO msgtext(folder, key, subject, sender, body, from_addr, to_addr, \
             cc_addr, size, date, internal_date, message_id, flags, has_attachments) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                &e.folder,
                &e.key,
                &subject_enc,
                &sender_enc,
                &body_enc,
                &from_enc,
                &to_enc,
                &cc_enc,
                e.size,
                msg.date,
                internal_date,
                &mid_enc,
                e.flags,
                if has_attachments { 1i64 } else { 0i64 },
            ],
        )?;
        let id = tx.last_insert_rowid();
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
        // Reconcile in a single streaming pass: old entries are removed from
        // this map as their rows are visited, and anything left over was
        // deleted remotely. Memory stays bounded by index metadata instead
        // of materialising every message body in a multi-GB folder.
        let indexed = self.indexed_entries(Some(folder))?;
        let mut indexed_by_key: HashMap<String, (i64, Entry)> = indexed
            .into_iter()
            .map(|(id, entry)| (entry.key.clone(), (id, entry)))
            .collect();

        let tx = self.conn.transaction()?;
        store.for_each_row(folder, |row| {
            let cur = Entry {
                folder: folder.to_string(),
                key: row.key.clone(),
                size: row.raw.len() as i64,
                mtime: row.date,
                flags: row.flags.0 as i64,
            };
            match indexed_by_key.remove(&row.key) {
                Some((id, prev)) => {
                    if cur.size != prev.size || cur.mtime != prev.mtime {
                        Self::delete_msg(&tx, id)?;
                        Self::insert_msg(&tx, store, &cur, &row.raw)?;
                    } else if cur.flags != prev.flags {
                        tx.execute(
                            "UPDATE msgtext SET flags=?1 WHERE id=?2",
                            params![cur.flags, id],
                        )?;
                    }
                }
                None => {
                    Self::insert_msg(&tx, store, &cur, &row.raw)?;
                }
            }
            Ok(true)
        })?;
        for (id, _) in indexed_by_key.values() {
            Self::delete_msg(&tx, *id)?;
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

    /// Remove one message from the index (fast local move/expunge path).
    pub(crate) fn remove_folder_message(&mut self, folder: &str, key: &str) -> StoreResult<()> {
        let tx = self.conn.transaction()?;
        let ids: Vec<i64> = {
            let mut stmt =
                tx.prepare("SELECT id FROM msgtext WHERE folder=?1 AND key=?2")?;
            let rows = stmt.query_map(params![folder, key], |r| r.get::<_, i64>(0))?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row?);
            }
            ids
        };
        for id in ids {
            Self::delete_msg(&tx, id)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Insert one message into the index without a folder scan (fast local
    /// move path). Keeps the folder freshness marker matching the store.
    pub(crate) fn insert_folder_message(
        &mut self,
        store: &Store,
        folder: &str,
        key: &str,
        raw: &[u8],
        flags: Flags,
        date: i64,
    ) -> StoreResult<()> {
        let entry = Entry {
            folder: folder.to_string(),
            key: key.to_string(),
            size: raw.len() as i64,
            mtime: date,
            flags: flags.0 as i64,
        };
        let tx = self.conn.transaction()?;
        let ids: Vec<i64> = {
            let mut stmt =
                tx.prepare("SELECT id FROM msgtext WHERE folder=?1 AND key=?2")?;
            let rows = stmt.query_map(params![folder, key], |r| r.get::<_, i64>(0))?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row?);
            }
            ids
        };
        for id in ids {
            Self::delete_msg(&tx, id)?;
        }
        Self::insert_msg(&tx, store, &entry, raw)?;
        if let Some((len, secs, nanos)) = store.gloda_fingerprint(folder) {
            tx.execute(
                "INSERT INTO gloda_state(folder, len, secs, nanos) VALUES(?1, ?2, ?3, ?4) \
                 ON CONFLICT(folder) DO UPDATE SET len=excluded.len, secs=excluded.secs, nanos=excluded.nanos",
                params![folder, len, secs, nanos],
            )?;
        }
        tx.commit()?;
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

    /// Decrypt every message's plain-text body in one folder for the
    /// in-memory quick-filter index. Returns `(key, lowercased_body)` pairs.
    pub(crate) fn folder_body_texts(
        &self,
        store: &Store,
        folder: &str,
    ) -> StoreResult<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, body FROM msgtext WHERE folder=?1")?;
        let rows = stmt.query_map(params![folder], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (key, enc) = row?;
            let plain = if secure::is_vault_data(&enc) {
                secure::open_vault(&store.current_key(), &enc)?
            } else {
                enc
            };
            let body = String::from_utf8(plain)
                .map_err(|_| StoreError::Invalid("gloda field is not UTF-8".into()))?;
            out.push((key, body.to_lowercase()));
        }
        Ok(out)
    }

    /// Search one fresh folder using only the index. Returns `None` when
    /// the query needs a feature the FTS index cannot narrow (regex/short
    /// terms), so the caller falls back to the Parquet scan.
    pub(crate) fn search_folder(
        &self,
        store: &Store,
        folder: &str,
        q: &SearchQuery,
        tags: &HashMap<String, Vec<String>>,
        cap: usize,
        cancel: Option<&AtomicBool>,
    ) -> Option<StoreResult<(Vec<MessageMeta>, bool)>> {
        Some(self.search_folder_inner(store, folder, q, tags, cap, cancel))
    }

    #[allow(clippy::too_many_arguments)]
    fn search_folder_inner(
        &self,
        store: &Store,
        folder: &str,
        q: &SearchQuery,
        tags: &HashMap<String, Vec<String>>,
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
        sql.push_str(" WHERE m.folder = ?");
        sql.push_str(&filter_sql);
        sql.push_str(" ORDER BY COALESCE(m.date, m.internal_date, 0) DESC");

        let mut stmt = self.conn.prepare(&sql)?;
        let mut bind: Vec<rusqlite::types::Value> = Vec::new();
        bind.push(rusqlite::types::Value::Text(folder.to_string()));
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
            let message_id = match row.get::<_, Option<Vec<u8>>>(6)? {
                Some(b) => Some(Self::decrypt_field(store, b)?),
                None => None,
            };
            let from_addr = Self::decrypt_field(store, row.get(7)?)?;
            let to_addr = Self::decrypt_field(store, row.get(8)?)?;
            let cc_addr = Self::decrypt_field(store, row.get(9)?)?;
            let subject = Self::decrypt_field(store, row.get(10)?)?;
            let body = Self::decrypt_field(store, row.get(11)?)?;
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
