// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's mailnews/db/gloda
// (Gloda global search index) (MPL-2.0); see NOTICE.

//! Gloda-style persistent full-text index (`mailnews/db/gloda`):
//! an SQLite FTS5 external-content index over subject/sender/body,
//! stored as `<profile>/gloda.sqlite3`. Reconciled incrementally on
//! every search (new/changed/vanished/moved Maildir files by
//! `(folder,key,size,mtime)`), then used to narrow search candidates;
//! every candidate is verified with the exact `SearchQuery` matcher,
//! so results stay correct even where FTS tokenization differs.
//! Any index failure falls back to the plain folder scan.

use rusqlite::{params, Connection};
use rustbird_core::{format_addresses, SearchQuery, SearchTerm};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::{Store, StoreResult};

impl From<rusqlite::Error> for crate::StoreError {
    fn from(e: rusqlite::Error) -> Self {
        crate::StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            e.to_string(),
        ))
    }
}

pub(crate) struct Gloda {
    conn: Connection,
}

#[derive(Clone, PartialEq)]
struct Entry {
    folder: String,
    key: String,
    size: i64,
    mtime: i64,
}

impl Gloda {
    pub fn open(db_path: &Path) -> StoreResult<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS msgtext(
               id INTEGER PRIMARY KEY, folder TEXT NOT NULL, key TEXT NOT NULL,
               subject TEXT NOT NULL DEFAULT '', sender TEXT NOT NULL DEFAULT '',
               body TEXT NOT NULL DEFAULT '');
             CREATE UNIQUE INDEX IF NOT EXISTS msgtext_folder_key ON msgtext(folder, key);
             CREATE TABLE IF NOT EXISTS msgmeta(id INTEGER PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL);
             CREATE VIRTUAL TABLE IF NOT EXISTS gloda USING fts5(
               subject, sender, body, content='msgtext', content_rowid='id');",
        )?;
        Ok(Gloda { conn })
    }

    fn current_entries(store: &Store, folder: Option<&str>) -> StoreResult<Vec<Entry>> {
        let folders: Vec<String> = match folder {
            Some(f) => vec![f.to_string()],
            None => store.list_folders()?,
        };
        let mut out = Vec::new();
        for f in folders {
            for p in store.scan_folder_entries(&f)? {
                let (key, _) = (Store::entry_key(&p), ());
                let md = std::fs::metadata(&p)?;
                let mtime = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                out.push(Entry {
                    folder: f.clone(),
                    key,
                    size: md.len() as i64,
                    mtime,
                });
            }
        }
        Ok(out)
    }

    fn indexed_entries(&self, folder: Option<&str>) -> StoreResult<Vec<(i64, Entry)>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.id, m.folder, m.key, COALESCE(g.size, 0), COALESCE(g.mtime, 0) \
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

    fn insert_msg(tx: &Connection, store: &Store, e: &Entry) -> StoreResult<()> {
        let path = store.path_for_entry(&e.folder, &e.key)?;
        let bytes = std::fs::read(&path)?;
        let msg = rustbird_mime::parse_message_lazy_attachments(&bytes);
        let mut sender = format_addresses(&msg.from);
        let to = format_addresses(&msg.to);
        if !to.is_empty() {
            sender.push(' ');
            sender.push_str(&to);
        }
        let cc = format_addresses(&msg.cc);
        if !cc.is_empty() {
            sender.push(' ');
            sender.push_str(&cc);
        }
        tx.execute(
            "INSERT INTO msgtext(folder, key, subject, sender, body) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![e.folder, e.key, msg.subject, sender, msg.text_body],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO gloda(gloda, rowid, subject, sender, body) VALUES('insert', ?1, ?2, ?3, ?4)",
            params![id, msg.subject, sender, msg.text_body],
        )?;
        tx.execute(
            "INSERT INTO msgmeta(id, size, mtime) VALUES(?1, ?2, ?3)",
            params![id, e.size, e.mtime],
        )?;
        Ok(())
    }

    /// Bring the index in line with the store (one folder, or all).
    pub(crate) fn reconcile(&mut self, store: &Store, folder: Option<&str>) -> StoreResult<()> {
        // msgmeta is created in open().
        let current = Self::current_entries(store, folder)?;
        let indexed = self.indexed_entries(folder)?;
        let cur_map: HashMap<(String, String), &Entry> = current
            .iter()
            .map(|e| ((e.folder.clone(), e.key.clone()), e))
            .collect();
        let idx_map: HashMap<(String, String), (i64, &Entry)> = indexed
            .iter()
            .map(|(id, e)| ((e.folder.clone(), e.key.clone()), (*id, e)))
            .collect();

        let mut removed: Vec<(i64, Entry)> = Vec::new();
        let mut changed: Vec<(i64, Entry, Entry)> = Vec::new();
        for (id, e) in &indexed {
            match cur_map.get(&(e.folder.clone(), e.key.clone())) {
                None => removed.push((*id, e.clone())),
                Some(cur) => {
                    if cur.size != e.size || cur.mtime != e.mtime {
                        changed.push((*id, e.clone(), (*cur).clone()));
                    }
                }
            }
        }
        let mut added: Vec<Entry> = Vec::new();
        for e in &current {
            if !idx_map.contains_key(&(e.folder.clone(), e.key.clone())) {
                added.push(e.clone());
            }
        }
        // Move detection: same key in another folder with identical
        // size+mtime is a rename — just update the folder column.
        let mut moves: Vec<(i64, String)> = Vec::new();
        let mut still_added: Vec<Entry> = Vec::new();
        for a in &added {
            if let Some(pos) = removed
                .iter()
                .position(|(_, r)| r.key == a.key && r.size == a.size && r.mtime == a.mtime)
            {
                let (id, _) = removed.remove(pos);
                moves.push((id, a.folder.clone()));
            } else {
                still_added.push(a.clone());
            }
        }

        let tx = self.conn.transaction()?;
        for (id, folder) in &moves {
            tx.execute(
                "UPDATE msgtext SET folder=?1 WHERE id=?2",
                params![folder, id],
            )?;
        }
        for (id, _, _) in &changed {
            Self::delete_msg(&tx, *id)?;
        }
        for (id, _) in &removed {
            Self::delete_msg(&tx, *id)?;
        }
        for (_, _, cur) in &changed {
            Self::insert_msg(&tx, store, cur)?;
        }
        for e in &still_added {
            Self::insert_msg(&tx, store, e)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Candidate (folder, key) pairs from the FTS index for the text-ish
    /// terms of `q`, or `None` when the query has no indexable term
    /// (caller falls back to a plain scan).
    pub fn candidates(
        &self,
        q: &SearchQuery,
        folder: Option<&str>,
    ) -> Option<Vec<(String, String)>> {
        let mut exprs: Vec<String> = Vec::new();
        for t in &q.terms {
            let text = match t {
                SearchTerm::Text(s)
                | SearchTerm::From(s)
                | SearchTerm::To(s)
                | SearchTerm::Subject(s) => s,
                _ => continue,
            };
            for tok in text.split(|c: char| !c.is_alphanumeric()) {
                if tok.chars().count() >= 3 {
                    exprs.push(format!(
                        "\"{}\"*",
                        tok.to_ascii_lowercase().replace('"', "\"\"")
                    ));
                }
            }
        }
        if exprs.is_empty() {
            return None;
        }
        let expr = exprs.join(" AND ");
        let sql = "SELECT m.folder, m.key FROM gloda g JOIN msgtext m ON m.id = g.rowid \
                   WHERE g MATCH ?1 AND (?2 IS NULL OR m.folder = ?2)";
        let mut stmt = self.conn.prepare(sql).ok()?;
        let rows = stmt
            .query_map(params![expr, folder], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .ok()?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.ok()?);
        }
        Some(out)
    }
}

pub(crate) fn gloda_db_path(store_root: &Path) -> PathBuf {
    // Production roots are `<profile>/Mail`; keep the DB in the profile.
    // Test roots are arbitrary dirs — keep the DB inside the root then.
    let named_mail = store_root.file_name().is_some_and(|n| n == "Mail");
    match named_mail.then(|| store_root.parent()).flatten() {
        Some(p) => p.join("gloda.sqlite3"),
        None => store_root.join("gloda.sqlite3"),
    }
}
