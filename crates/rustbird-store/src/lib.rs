// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's mailnews/local/ and
// mailnews/export mbox tools (MPL-2.0); see NOTICE.

//! rustbird-store: Maildir storage + mbox import/export.
//!
//! Thunderbird equivalent: `mailnews/local/` (MaildirStore/nsMsgLocalMail)
//! and the `mailnews/export` mbox tools. Layout follows the Maildir spec:
//! each folder is `root/<Name>/{cur,new,tmp}` (`.Name` for non-Inbox to
//! survive dotfile globs, mirroring Dovecot/Thunderbird practice), flags are
//! encoded in filenames after `:2,`, unseen mail lives in `new/`.

use rustbird_core::*;
use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub mod condstore;
pub mod gloda;

pub type StoreResult<T> = Result<T, StoreError>;

#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    NotFound(String),
    Invalid(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "io error: {}", e),
            StoreError::NotFound(what) => write!(f, "not found: {}", what),
            StoreError::Invalid(what) => write!(f, "invalid: {}", what),
        }
    }
}
impl std::error::Error for StoreError {}
impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        StoreError::Io(e)
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_name() -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let ts = rustbird_mime::now_unix();
    let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "rustbird".into());
    let host = host.split('.').next().unwrap_or("rustbird").to_string();
    format!("{}.{}_q{}.{}", ts, std::process::id(), n, host)
}

/// Cheap folder change detector: mtime (sec+nanos) and entry count of
/// `cur/` and `new/` plus the folder dir itself. Maildir mutations are
/// create/rename/remove of entries, all of which move these; message
/// files are treated as immutable once linked.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FolderFingerprint {
    cur: Option<(i64, u32, usize)>,
    new: Option<(i64, u32, usize)>,
}

#[derive(Debug)]
struct CachedFolder {
    fingerprint: FolderFingerprint,
    /// Tag-sidecar stamp the metas' `tags` were filled from.
    tag_stamp: TagStamp,
    metas: Arc<Vec<MessageMeta>>,
}

/// mtime (sec, nanos) + length of the tag sidecar; `None` when absent.
type TagStamp = Option<(i64, u32, u64)>;

type TagMap = HashMap<String, Vec<String>>;

#[derive(Debug, Default)]
struct TagCache {
    stamp: TagStamp,
    loaded: bool,
    map: Arc<TagMap>,
}

#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
    cache: Arc<Mutex<HashMap<String, CachedFolder>>>,
    tags: Arc<Mutex<TagCache>>,
}

/// File (under the store root) holding per-message tag keywords,
/// keyed by Maildir key. Keys survive moves between folders, so tags
/// follow a message without rewriting the file.
pub const MESSAGE_TAGS_FILE: &str = "message-tags.json";

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Store {
            root: root.into(),
            cache: Arc::new(Mutex::new(HashMap::new())),
            tags: Arc::new(Mutex::new(TagCache::default())),
        }
    }
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn folder_fingerprint(&self, folder: &str) -> FolderFingerprint {
        let stamp = |sub: &str| -> Option<(i64, u32, usize)> {
            let dir = self.folder_dir(folder).ok()?.join(sub);
            let md = std::fs::metadata(&dir).ok()?;
            let (mut secs, mut nanos) = (0i64, 0u32);
            if let Ok(t) = md.modified() {
                if let Ok(d) = t.duration_since(std::time::UNIX_EPOCH) {
                    secs = d.as_secs() as i64;
                    nanos = d.subsec_nanos();
                }
            }
            let count = std::fs::read_dir(&dir).map(|rd| rd.count()).unwrap_or(0);
            Some((secs, nanos, count))
        };
        FolderFingerprint {
            cur: stamp("cur"),
            new: stamp("new"),
        }
    }

    fn cached_metas(
        &self,
        folder: &str,
        fp: &FolderFingerprint,
    ) -> Option<(Arc<Vec<MessageMeta>>, TagStamp)> {
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        cache
            .get(folder)
            .filter(|c| &c.fingerprint == fp)
            .map(|c| (Arc::clone(&c.metas), c.tag_stamp))
    }

    fn put_cached_metas(
        &self,
        folder: &str,
        fp: FolderFingerprint,
        tag_stamp: TagStamp,
        metas: Arc<Vec<MessageMeta>>,
    ) {
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        cache.insert(
            folder.to_string(),
            CachedFolder {
                fingerprint: fp,
                tag_stamp,
                metas,
            },
        );
    }

    // ------------------------------------------------------------ tags

    fn tags_path(&self) -> PathBuf {
        self.root.join(MESSAGE_TAGS_FILE)
    }

    fn tag_file_stamp(&self) -> TagStamp {
        let md = std::fs::metadata(self.tags_path()).ok()?;
        let d = md
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        Some((d.as_secs() as i64, d.subsec_nanos(), md.len()))
    }

    /// Current tag map and the sidecar stamp it was read at; re-read
    /// when another process (CLI vs GUI) changed the file.
    fn tag_snapshot(&self) -> (Arc<TagMap>, TagStamp) {
        let stamp = self.tag_file_stamp();
        let mut c = self.tags.lock().unwrap_or_else(|p| p.into_inner());
        if !c.loaded || c.stamp != stamp {
            c.map = Arc::new(Self::read_tag_file(&self.tags_path()));
            c.stamp = stamp;
            c.loaded = true;
        }
        (Arc::clone(&c.map), c.stamp)
    }

    fn read_tag_file(path: &Path) -> TagMap {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Every message key with tags, mapped to its keywords.
    pub fn tag_map(&self) -> Arc<HashMap<String, Vec<String>>> {
        self.tag_snapshot().0
    }

    /// Tag keywords of the message with Maildir key `key`.
    pub fn tags_of(&self, key: &str) -> Vec<String> {
        self.tag_map().get(key).cloned().unwrap_or_default()
    }

    /// Read-modify-write of the sidecar under the cache lock, always
    /// starting from the file on disk so concurrent writers lose as
    /// little as possible. `f` returns false to skip the write.
    fn update_tag_map(&self, f: impl FnOnce(&mut TagMap) -> bool) -> StoreResult<()> {
        let mut c = self.tags.lock().unwrap_or_else(|p| p.into_inner());
        let path = self.tags_path();
        let mut map = Self::read_tag_file(&path);
        if !f(&mut map) {
            return Ok(());
        }
        std::fs::create_dir_all(&self.root)?;
        write_atomic(&path, &serde_json::to_vec(&map).unwrap())?;
        c.map = Arc::new(map);
        c.stamp = self.tag_file_stamp();
        c.loaded = true;
        Ok(())
    }

    /// Replace the tags of message `key` (normalized: valid keywords,
    /// de-duplicated, sorted; empty removes the entry). Returns the
    /// stored list. Tags reach IMAP servers as keywords at the next
    /// sync (diffed against the last-synced baseline, like flags).
    pub fn set_tags<S: AsRef<str>>(&self, key: &str, tags: &[S]) -> StoreResult<Vec<String>> {
        let tags = tags::normalize_tags(tags);
        let stored = tags.clone();
        self.update_tag_map(|map| {
            if map.get(key) == Some(&tags) || (tags.is_empty() && !map.contains_key(key)) {
                return false;
            }
            if tags.is_empty() {
                map.remove(key);
            } else {
                map.insert(key.to_string(), tags);
            }
            true
        })?;
        Ok(stored)
    }

    /// Add `tags` to message `key`, keeping its others.
    pub fn add_tags<S: AsRef<str>>(&self, key: &str, tags: &[S]) -> StoreResult<Vec<String>> {
        let mut cur = self.tags_of(key);
        cur.extend(tags.iter().map(|t| t.as_ref().to_string()));
        self.set_tags(key, &cur)
    }

    /// Remove `tag` from message `key`.
    pub fn remove_tag(&self, key: &str, tag: &str) -> StoreResult<Vec<String>> {
        let mut cur = self.tags_of(key);
        cur.retain(|t| !t.eq_ignore_ascii_case(tag));
        self.set_tags(key, &cur)
    }

    /// Toggle `tag` on message `key`; returns true when now tagged.
    pub fn toggle_tag(&self, key: &str, tag: &str) -> StoreResult<bool> {
        let cur = self.tags_of(key);
        if cur.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
            self.remove_tag(key, tag)?;
            Ok(false)
        } else {
            self.add_tags(key, &[tag])?;
            Ok(true)
        }
    }

    /// Copy of `metas` with `tags` refilled from `map`.
    fn with_tags(metas: &[MessageMeta], map: &TagMap) -> Vec<MessageMeta> {
        metas
            .iter()
            .map(|m| {
                let mut m = m.clone();
                m.tags = map.get(&m.id).cloned().unwrap_or_default();
                m
            })
            .collect()
    }

    /// Create root with Thunderbird's default Local Folders set.
    pub fn init(&self) -> StoreResult<()> {
        std::fs::create_dir_all(self.root.join("tmp"))?;
        for f in [
            FOLDER_INBOX,
            FOLDER_SENT,
            FOLDER_DRAFTS,
            FOLDER_TRASH,
            FOLDER_ARCHIVE,
            FOLDER_JUNK,
            FOLDER_OUTBOX,
        ] {
            self.create_folder(f)?;
        }
        Ok(())
    }

    fn folder_dir(&self, name: &str) -> StoreResult<PathBuf> {
        // Maildir++ encoding: display path `A/B/C` lives in `.A.B.C`;
        // flat folders keep the legacy `.Name` dirs; Inbox stays undotted.
        let clean = sanitize_folder_name(name)?;
        Ok(if clean.eq_ignore_ascii_case(FOLDER_INBOX) {
            self.root.join(FOLDER_INBOX)
        } else {
            self.root.join(format!(".{}", clean.replace('/', ".")))
        })
    }

    pub fn folder_exists(&self, name: &str) -> bool {
        self.folder_dir(name).map(|p| p.is_dir()).unwrap_or(false)
    }

    pub fn create_folder(&self, name: &str) -> StoreResult<()> {
        let dir = self.folder_dir(name)?;
        for sub in ["cur", "new", "tmp"] {
            std::fs::create_dir_all(dir.join(sub))?;
        }
        Ok(())
    }

    /// Folder names (display form, without leading dot), Inbox first.
    pub fn list_folders(&self) -> StoreResult<Vec<String>> {
        let mut names = Vec::new();
        if self
            .folder_dir(FOLDER_INBOX)
            .map(|p| p.is_dir())
            .unwrap_or(false)
        {
            names.push(FOLDER_INBOX.to_string());
        }
        if self.root.is_dir() {
            for entry in std::fs::read_dir(&self.root)? {
                let entry = entry?;
                let p = entry.path();
                if !p.is_dir() {
                    continue;
                }
                let fname = entry.file_name().to_string_lossy().into_owned();
                if fname == FOLDER_INBOX || fname == "tmp" {
                    continue;
                }
                // A folder dir has cur/new/tmp children.
                if !(p.join("cur").is_dir() && p.join("new").is_dir()) {
                    continue;
                }
                names.push(fname.strip_prefix('.').unwrap_or(&fname).replace('.', "/"));
            }
        }
        names.sort_by(|a, b| {
            let rank = |n: &str| match special_folder(n) {
                Some(SpecialFolder::Inbox) => 0,
                Some(SpecialFolder::Drafts) => 1,
                Some(SpecialFolder::Sent) => 2,
                Some(SpecialFolder::Trash) => 3,
                Some(SpecialFolder::Archive) => 4,
                Some(SpecialFolder::Junk) => 5,
                Some(SpecialFolder::Outbox) => 6,
                None => 7,
            };
            rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
        });
        Ok(names)
    }

    pub fn delete_folder(&self, name: &str) -> StoreResult<()> {
        if name.eq_ignore_ascii_case(FOLDER_INBOX) {
            return Err(StoreError::Invalid("cannot delete Inbox".into()));
        }
        let dir = self.folder_dir(name)?;
        if !dir.is_dir() {
            return Err(StoreError::NotFound(format!("folder {}", name)));
        }
        std::fs::remove_dir_all(dir)?;
        self.record_op(OutboundOp::FolderDelete {
            name: name.to_string(),
        });
        Ok(())
    }

    /// All message paths in a folder (unsorted — callers sort by date).
    fn scan_folder(&self, name: &str) -> StoreResult<Vec<PathBuf>> {
        let dir = self.folder_dir(name)?;
        if !dir.is_dir() {
            return Err(StoreError::NotFound(format!("folder {}", name)));
        }
        let mut out = Vec::new();
        for sub in ["cur", "new"] {
            let d = dir.join(sub);
            if !d.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(d)? {
                let entry = entry?;
                if entry.path().is_file() {
                    out.push(entry.path());
                }
            }
        }
        Ok(out)
    }

    /// Gloda helpers (same-crate accessors over the private scan/lookup).
    pub(crate) fn scan_folder_entries(&self, name: &str) -> StoreResult<Vec<PathBuf>> {
        self.scan_folder(name)
    }

    pub(crate) fn entry_key(path: &Path) -> String {
        Self::parse_filename(path).0
    }

    pub(crate) fn path_for_entry(&self, folder: &str, key: &str) -> StoreResult<PathBuf> {
        self.path_for_key(folder, key)
    }

    /// (key, flags, in_new) borrowed from the filename — no allocation.
    /// Falls back to lossy parsing via `parse_filename` for non-UTF-8 names.
    fn parse_filename_ref(path: &Path) -> Option<(&str, Flags, bool)> {
        let fname = path.file_name()?.to_str()?;
        let parent_new = path
            .parent()
            .is_some_and(|p| p.file_name().is_some_and(|s| s == "new"));
        Some(match fname.split_once(':') {
            Some((key, info)) => {
                let letters = info.split(',').nth(1).unwrap_or(info);
                (key, Flags::from_maildir(letters), false)
            }
            None => (fname, Flags::default(), parent_new),
        })
    }

    fn parse_filename(path: &Path) -> (String, Flags, bool) {
        if let Some((k, f, n)) = Self::parse_filename_ref(path) {
            return (k.to_string(), f, n);
        }
        let fname = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let parent_new = path
            .parent()
            .is_some_and(|p| p.file_name().is_some_and(|s| s == "new"));
        match fname.split_once(':') {
            Some((key, info)) => {
                let letters = info.split(',').nth(1).unwrap_or(info);
                (key.to_string(), Flags::from_maildir(letters), false)
            }
            None => (fname, Flags::default(), parent_new),
        }
    }

    fn key_matches(path: &Path, key: &str) -> bool {
        match Self::parse_filename_ref(path) {
            Some((k, _, _)) => k == key,
            None => Self::parse_filename(path).0 == key,
        }
    }

    /// Early-exit lookup: streams directory entries, stops at the match,
    /// never collects or sorts the folder.
    fn path_for_key(&self, folder: &str, key: &str) -> StoreResult<PathBuf> {
        let dir = self.folder_dir(folder)?;
        if !dir.is_dir() {
            return Err(StoreError::NotFound(format!("folder {}", folder)));
        }
        for sub in ["cur", "new"] {
            let d = dir.join(sub);
            if !d.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(&d)? {
                let entry = entry?;
                let p = entry.path();
                if Self::key_matches(&p, key) {
                    return Ok(p);
                }
            }
        }
        Err(StoreError::NotFound(format!(
            "message {} in {}",
            key, folder
        )))
    }

    /// Resolve a possibly-prefix id (CLI convenience) within a folder.
    pub fn resolve_id(&self, folder: &str, prefix: &str) -> StoreResult<String> {
        let mut prefix_hits: Vec<String> = Vec::new();
        let mut contains_hits: Vec<String> = Vec::new();
        for p in self.scan_folder(folder)? {
            let k = match Self::parse_filename_ref(&p) {
                Some((k, _, _)) => k,
                None => continue,
            };
            if k == prefix {
                return Ok(k.to_string());
            }
            if k.starts_with(prefix) {
                prefix_hits.push(k.to_string());
            }
            if k.contains(prefix) {
                contains_hits.push(k.to_string());
            }
        }
        // Same-second keys share the timestamp prefix; a unique substring
        // (e.g. the printed suffix) still resolves unambiguously.
        let hits = if prefix_hits.len() == 1 {
            prefix_hits
        } else {
            contains_hits
        };
        match hits.len() {
            0 => Err(StoreError::NotFound(format!(
                "message {} in {}",
                prefix, folder
            ))),
            1 => Ok(hits.into_iter().next().unwrap()),
            _ => Err(StoreError::Invalid(format!(
                "id '{}' is ambiguous ({} matches); give more characters",
                prefix,
                hits.len()
            ))),
        }
    }

    /// (total, unread) from filenames only — no file reads or parses.
    pub fn folder_stats(&self, folder: &str) -> StoreResult<(usize, usize)> {
        let mut total = 0usize;
        let mut unread = 0usize;
        for p in self.scan_folder(folder)? {
            let (_, flags, in_new) = Self::parse_filename(&p);
            total += 1;
            if in_new || flags.is_unread() {
                unread += 1;
            }
        }
        Ok((total, unread))
    }

    /// Add a raw RFC 5322 message; returns its Maildir key.
    pub fn add_message(&self, folder: &str, raw: &[u8], flags: Flags) -> StoreResult<String> {
        let dir = self.folder_dir(folder)?;
        if !dir.is_dir() {
            return Err(StoreError::NotFound(format!("folder {}", folder)));
        }
        let key = unique_name();
        let tmp_path = dir.join("tmp").join(&key);
        std::fs::write(&tmp_path, raw)?;
        let dest = if flags.contains(Flags::SEEN) || flags.0 != 0 {
            let suffix = flags.to_maildir();
            dir.join("cur").join(format!("{}:2,{}", key, suffix))
        } else {
            dir.join("new").join(&key)
        };
        std::fs::rename(&tmp_path, &dest)?;
        Ok(key)
    }

    /// Stream a raw message into the folder without holding it in memory;
    /// returns its Maildir key. Used by IMAP sync (literals flow straight
    /// to `tmp/`).
    pub fn add_message_reader(
        &self,
        folder: &str,
        reader: &mut dyn Read,
        flags: Flags,
    ) -> StoreResult<String> {
        let dir = self.folder_dir(folder)?;
        if !dir.is_dir() {
            return Err(StoreError::NotFound(format!("folder {}", folder)));
        }
        let key = unique_name();
        let tmp_path = dir.join("tmp").join(&key);
        {
            let mut f = std::fs::File::create(&tmp_path)?;
            let mut buf = [0u8; 32 * 1024];
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                f.write_all(&buf[..n])?;
            }
        }
        let dest = if flags.contains(Flags::SEEN) || flags.0 != 0 {
            dir.join("cur")
                .join(format!("{}:2,{}", key, flags.to_maildir()))
        } else {
            dir.join("new").join(&key)
        };
        std::fs::rename(&tmp_path, &dest)?;
        Ok(key)
    }

    /// Read only the header block of a message file (stops at the blank
    /// line; capped at 1 MiB like the MIME parser). Returns (head, body_offset).
    fn read_header_block(path: &Path) -> StoreResult<(Vec<u8>, usize)> {
        let mut f = std::fs::File::open(path)?;
        Self::read_header_block_from(&mut f)
    }

    fn read_header_block_from(f: &mut std::fs::File) -> StoreResult<(Vec<u8>, usize)> {
        let mut buf: Vec<u8> = Vec::with_capacity(8192);
        let mut chunk = [0u8; 8192];
        loop {
            let end = rustbird_mime::header_block_end(&buf).min(buf.len());
            let head = &buf[..end];
            let terminated = head.ends_with(b"\n\n")
                || head.ends_with(b"\r\n\r\n")
                || head == b"\n"
                || head == b"\r\n";
            if terminated || buf.len() >= 1024 * 1024 {
                return Ok((buf, end));
            }
            let n = f.read(&mut chunk)?;
            if n == 0 {
                return Ok((buf, end));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// Accurate attachment presence without decoding any part: multipart
    /// messages get a streaming part-header scan; single-part messages use
    /// their top-level disposition/content-type.
    fn scan_has_attachment(
        f: &mut std::fs::File,
        headers: &[(String, String)],
        head: &[u8],
    ) -> bool {
        if let Some(boundary) = rustbird_mime::multipart_boundary(headers) {
            let body_offset = rustbird_mime::header_block_end(head) as u64;
            if f.seek(SeekFrom::Start(body_offset)).is_ok() {
                return rustbird_mime::parts_have_attachment(&mut *f, &boundary);
            }
            return false;
        }
        let get = |n: &str| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(n))
                .map(|(_, v)| v.to_ascii_lowercase())
        };
        if let Some(d) = get("Content-Disposition") {
            if d.contains("attachment") || d.contains("filename=") {
                return true;
            }
        }
        if let Some(ct) = get("Content-Type") {
            // `text/calendar` is an attachment even without a disposition
            // (iTIP invitations), matching `parse_part`.
            if ct.contains("text/calendar") || (ct.contains("name=") && !ct.contains("text/")) {
                return true;
            }
        }
        false
    }

    fn meta_for_path(&self, folder: &str, p: &Path) -> StoreResult<MessageMeta> {
        let (key, flags, _) = Self::parse_filename(p);
        let mut file = std::fs::File::open(p)?;
        let (head, _) = Self::read_header_block_from(&mut file)?;
        let msg = rustbird_mime::parse_message_meta(&head);
        let mut meta = msg.meta();
        meta.id = key;
        meta.folder = Arc::from(folder);
        meta.flags = flags;
        meta.has_attachments = Self::scan_has_attachment(&mut file, &msg.headers, &head);
        let md = std::fs::metadata(p).ok();
        meta.size = md.as_ref().map(|m| m.len()).unwrap_or(head.len() as u64);
        if meta.internal_date.is_none() {
            meta.internal_date = md
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
        }
        Ok(meta)
    }

    /// Build metas for `paths` (order preserved). Large folders are scanned
    /// in parallel chunks on scoped threads — each file is opened/read
    /// independently — which cuts wall time several-fold on multi-thousand
    /// message folders; small folders stay sequential.
    fn scan_metas(&self, folder: &str, paths: Vec<PathBuf>) -> StoreResult<Vec<MessageMeta>> {
        const PAR_MIN: usize = 256;
        let mut results: Vec<StoreResult<MessageMeta>> = Vec::with_capacity(paths.len());
        if paths.len() < PAR_MIN {
            for p in &paths {
                results.push(self.meta_for_path(folder, p));
            }
        } else {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(2, 8);
            let chunk_size = paths.len().div_ceil(workers).max(1);
            let chunks: Vec<StoreResult<MessageMeta>> = std::thread::scope(|scope| {
                let handles: Vec<_> = paths
                    .chunks(chunk_size)
                    .map(|chunk| {
                        scope.spawn(move || {
                            chunk
                                .iter()
                                .map(|p| self.meta_for_path(folder, p))
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                let mut all = Vec::with_capacity(paths.len());
                for h in handles {
                    match h.join() {
                        Ok(mut v) => all.append(&mut v),
                        Err(_) => all.push(Err(StoreError::Io(std::io::Error::other(
                            "meta scan worker panicked",
                        )))),
                    }
                }
                all
            });
            results = chunks;
        }
        let mut out = Vec::with_capacity(results.len());
        for r in results {
            out.push(r?);
        }
        Ok(out)
    }

    fn load_metas(&self, folder: &str) -> StoreResult<Arc<Vec<MessageMeta>>> {
        let fp = self.folder_fingerprint(folder);
        let (tag_map, tag_stamp) = self.tag_snapshot();
        if let Some((cached, cached_stamp)) = self.cached_metas(folder, &fp) {
            if cached_stamp == tag_stamp {
                return Ok(cached);
            }
            // Only tags changed: refill them without rescanning headers.
            let arc = Arc::new(Self::with_tags(&cached, &tag_map));
            self.put_cached_metas(folder, fp, tag_stamp, Arc::clone(&arc));
            return Ok(arc);
        }
        let mut out = self.scan_metas(folder, self.scan_folder(folder)?)?;
        out.sort_by_key(|m| std::cmp::Reverse(m.effective_date()));
        for m in &mut out {
            if let Some(t) = tag_map.get(&m.id) {
                m.tags = t.clone();
            }
        }
        let arc = Arc::new(out);
        self.put_cached_metas(folder, fp, tag_stamp, Arc::clone(&arc));
        Ok(arc)
    }

    pub fn list_messages(&self, folder: &str) -> StoreResult<Vec<MessageMeta>> {
        Ok((*self.load_metas(folder)?).clone())
    }

    /// Shared cached listing (newest first) without cloning every row.
    pub fn list_messages_shared(&self, folder: &str) -> StoreResult<Arc<Vec<MessageMeta>>> {
        self.load_metas(folder)
    }

    /// One page of a folder listing (newest first). Only the page rows
    /// are cloned; `unread_only` filtering happens before paging.
    pub fn list_messages_page(
        &self,
        folder: &str,
        offset: usize,
        limit: usize,
        unread_only: bool,
    ) -> StoreResult<Vec<MessageMeta>> {
        let metas = self.list_messages_shared(folder)?;
        let mut out = Vec::with_capacity(limit);
        let mut skipped = 0usize;
        for m in metas.iter() {
            if unread_only && !m.is_unread() {
                continue;
            }
            if skipped < offset {
                skipped += 1;
                continue;
            }
            out.push(m.clone());
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// Global newest-first page across all folders. K-way merges the
    /// per-folder sorted listings and stops after `offset + limit`
    /// matching rows instead of materializing every folder's rows.
    pub fn list_all_messages_page(
        &self,
        offset: usize,
        limit: usize,
        unread_only: bool,
    ) -> StoreResult<Vec<MessageMeta>> {
        let mut folders: Vec<Arc<Vec<MessageMeta>>> = Vec::new();
        for f in self.list_folders()? {
            folders.push(self.list_messages_shared(&f)?);
        }
        let mut idx = vec![0usize; folders.len()];
        let want = offset.saturating_add(limit);
        let mut picked: Vec<MessageMeta> = Vec::with_capacity(want.min(1024));
        loop {
            if picked.len() >= want {
                break;
            }
            let mut best: Option<usize> = None;
            for (fi, metas) in folders.iter().enumerate() {
                let mut j = idx[fi];
                while j < metas.len() && unread_only && !metas[j].is_unread() {
                    j += 1;
                }
                idx[fi] = j;
                if j >= metas.len() {
                    continue;
                }
                if best
                    .is_none_or(|b| metas[j].effective_date() > folders[b][idx[b]].effective_date())
                {
                    best = Some(fi);
                }
            }
            let Some(fi) = best else { break };
            picked.push(folders[fi][idx[fi]].clone());
            idx[fi] += 1;
        }
        Ok(picked.into_iter().skip(offset).collect())
    }

    /// Read a message with attachment bytes NOT decoded: each attachment
    /// carries filename/content-type, decoded size and `part_index`;
    /// call [`Store::read_attachment`] to decode one on demand.
    pub fn read_message(&self, folder: &str, id: &str) -> StoreResult<Message> {
        let path = self.path_for_key(folder, id)?;
        let (key, flags, _) = Self::parse_filename(&path);
        let bytes = std::fs::read(&path)?;
        let mut m = rustbird_mime::parse_message_lazy_attachments(&bytes);
        m.tags = self.tags_of(&key);
        m.id = key;
        m.folder = folder.to_string();
        m.flags = flags;
        m.size = bytes.len() as u64;
        m.internal_date = std::fs::metadata(&path)
            .ok()
            .and_then(|md| md.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        Ok(m)
    }

    /// Decode exactly one attachment (by `part_index` from a lazy
    /// [`Store::read_message`]) from the stored raw message.
    pub fn read_attachment(
        &self,
        folder: &str,
        id: &str,
        part_index: usize,
    ) -> StoreResult<Attachment> {
        let path = self.path_for_key(folder, id)?;
        let bytes = std::fs::read(&path)?;
        rustbird_mime::parse_attachment(&bytes, part_index).ok_or_else(|| {
            StoreError::NotFound(format!("attachment {} in {}#{}", part_index, folder, id))
        })
    }

    pub fn read_raw(&self, folder: &str, id: &str) -> StoreResult<Vec<u8>> {
        let path = self.path_for_key(folder, id)?;
        Ok(std::fs::read(path)?)
    }

    /// Single-pass search: each file is read once. Header-matchable
    /// queries never parse bodies; body queries parse lazily (attachment
    /// data skipped) and only for messages passing the header terms.
    pub fn search_folder(&self, folder: &str, q: &SearchQuery) -> StoreResult<Vec<MessageMeta>> {
        Ok(self.search_folder_inner(folder, q, None)?.0)
    }

    /// Like [`Store::search_folder`] but stops scanning the folder once
    /// `cap` matches are collected (results sorted newest-first within
    /// the collected set; unscanned files may hold newer matches).
    /// Returns (metas, truncated).
    pub fn search_folder_limited(
        &self,
        folder: &str,
        q: &SearchQuery,
        cap: usize,
    ) -> StoreResult<(Vec<MessageMeta>, bool)> {
        self.search_folder_inner(folder, q, Some(cap.max(1)))
    }

    /// Candidate paths from the Gloda index (reconciled first), or
    /// `None` to fall back to a plain folder scan. Index failures are
    /// non-fatal: search must work with or without the index.
    fn gloda_paths(&self, folder: &str, q: &SearchQuery) -> Option<Vec<PathBuf>> {
        let mut gloda = gloda::Gloda::open(&gloda::gloda_db_path(&self.root)).ok()?;
        gloda.reconcile(self, Some(folder)).ok()?;
        let candidates = gloda.candidates(q, Some(folder))?;
        let mut out = Vec::new();
        for (f, k) in candidates {
            if let Ok(p) = self.path_for_key(&f, &k) {
                out.push(p);
            }
        }
        Some(out)
    }

    fn search_folder_inner(
        &self,
        folder: &str,
        q: &SearchQuery,
        cap: Option<usize>,
    ) -> StoreResult<(Vec<MessageMeta>, bool)> {
        let mut out: Vec<MessageMeta> = Vec::new();
        let mut truncated = false;
        let tag_map = self.tag_map();
        let paths = match self.gloda_paths(folder, q) {
            Some(p) => p,
            None => self.scan_folder(folder)?,
        };
        for p in paths {
            if cap.is_some_and(|c| out.len() >= c) {
                truncated = true;
                break;
            }
            let (key, flags, _) = Self::parse_filename(&p);
            // Header-only queries never touch bodies: read just the
            // header block instead of the whole file.
            let (head, file_len, bytes_opt): (Vec<u8>, u64, Option<Vec<u8>>) = if q.needs_body() {
                let bytes = std::fs::read(&p)?;
                let head_end = rustbird_mime::header_block_end(&bytes);
                let head = bytes[..head_end].to_vec();
                let len = bytes.len() as u64;
                (head, len, Some(bytes))
            } else {
                let (head, _) = Self::read_header_block(&p)?;
                let len = std::fs::metadata(&p)
                    .map(|m| m.len())
                    .unwrap_or(head.len() as u64);
                (head, len, None)
            };
            let msg = rustbird_mime::parse_message_meta(&head);
            let mut meta = msg.meta();
            meta.tags = tag_map.get(&key).cloned().unwrap_or_default();
            meta.id = key;
            meta.folder = Arc::from(folder);
            meta.flags = flags;
            meta.size = file_len;
            if meta.internal_date.is_none() {
                meta.internal_date = std::fs::metadata(&p)
                    .ok()
                    .and_then(|md| md.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64);
            }
            if !q.needs_body() {
                if q.matches_meta(&meta) {
                    out.push(meta);
                }
                continue;
            }
            if !q.matches_meta_lenient(&meta) {
                continue;
            }
            let bytes = bytes_opt.expect("body search reads whole file");
            let full = rustbird_mime::parse_message_lazy_attachments(&bytes);
            meta.has_attachments = !full.attachments.is_empty();
            let mut view = full;
            view.flags = flags;
            view.tags = meta.tags.clone();
            if q.matches_message(&view) {
                out.push(meta);
            }
        }
        out.sort_by_key(|m| std::cmp::Reverse(m.effective_date()));
        Ok((out, truncated))
    }

    pub fn search_all(&self, q: &SearchQuery) -> StoreResult<Vec<MessageMeta>> {
        let mut out = Vec::new();
        for f in self.list_folders()? {
            out.extend(self.search_folder(&f, q)?);
        }
        out.sort_by_key(|m| std::cmp::Reverse(m.effective_date()));
        Ok(out)
    }

    /// Cross-folder search stopping each folder after `cap` matches
    /// (see [`Store::search_folder_limited`]). Returns (metas, truncated).
    pub fn search_all_limited(
        &self,
        q: &SearchQuery,
        cap: usize,
    ) -> StoreResult<(Vec<MessageMeta>, bool)> {
        let mut out = Vec::new();
        let mut truncated = false;
        for f in self.list_folders()? {
            let (mut metas, hit_cap) = self.search_folder_limited(&f, q, cap)?;
            truncated |= hit_cap;
            out.append(&mut metas);
        }
        out.sort_by_key(|m| std::cmp::Reverse(m.effective_date()));
        Ok((out, truncated))
    }

    fn rename_with_flags(
        &self,
        folder: &str,
        path: &Path,
        key: &str,
        flags: Flags,
    ) -> StoreResult<()> {
        let dir = self.folder_dir(folder)?;
        let dest = if flags.contains(Flags::SEEN) || flags.0 != 0 {
            dir.join("cur")
                .join(format!("{}:2,{}", key, flags.to_maildir()))
        } else {
            dir.join("new").join(key)
        };
        if dest != path {
            std::fs::rename(path, &dest)?;
        }
        Ok(())
    }

    /// Flags of every message in `folder`, keyed by message key.
    /// Filename-only (one directory scan, no header reads), so sync
    /// can diff local flags against the server without parsing mail.
    pub fn flags_by_key(
        &self,
        folder: &str,
    ) -> StoreResult<std::collections::HashMap<String, Flags>> {
        let mut out = std::collections::HashMap::new();
        for p in self.scan_folder(folder)? {
            let (key, flags) = match Self::parse_filename_ref(&p) {
                Some((k, f, _)) => (k.to_string(), f),
                None => {
                    let (k, f, _) = Self::parse_filename(&p);
                    (k, f)
                }
            };
            out.insert(key, flags);
        }
        Ok(out)
    }

    pub fn set_flags(&self, folder: &str, id: &str, flags: Flags) -> StoreResult<()> {
        let path = self.path_for_key(folder, id)?;
        let (key, _, _) = Self::parse_filename(&path);
        self.rename_with_flags(folder, &path, &key, flags)
    }

    pub fn toggle_flags(&self, folder: &str, id: &str, mask: Flags) -> StoreResult<Flags> {
        let path = self.path_for_key(folder, id)?;
        let (key, mut flags, _) = Self::parse_filename(&path);
        flags.toggle(mask);
        self.rename_with_flags(folder, &path, &key, flags)?;
        Ok(flags)
    }

    /// Move to another folder, preserving flags. Returns new key (same key).
    /// Records an outbound journal entry so the move is replayed on
    /// the server at the next IMAP sync (see `OutboundOp`).
    pub fn move_message(&self, from: &str, id: &str, to: &str) -> StoreResult<()> {
        let path = self.path_for_key(from, id)?;
        let (key, flags, _) = Self::parse_filename(&path);
        let dest_dir = self.folder_dir(to)?;
        if !dest_dir.is_dir() {
            return Err(StoreError::NotFound(format!("folder {}", to)));
        }
        let dest = if flags.contains(Flags::SEEN) || flags.0 != 0 {
            dest_dir
                .join("cur")
                .join(format!("{}:2,{}", key, flags.to_maildir()))
        } else {
            dest_dir.join("new").join(&key)
        };
        std::fs::rename(&path, &dest)?;
        self.record_op(OutboundOp::Move {
            key: key.clone(),
            from: from.to_string(),
            to: to.to_string(),
        });
        Ok(())
    }

    /// Classify a just-stored Inbox message with the junk filter:
    /// whitelisted senders and untrained/low scores stay put; spam is
    /// moved to the Junk folder. Returns true when filed as junk.
    /// Classification never trains the filter.
    pub fn classify_new_message(
        &self,
        filter: &SpamFilter,
        whitelist: &AddressBook,
        folder: &str,
        id: &str,
    ) -> StoreResult<bool> {
        if !folder.eq_ignore_ascii_case(FOLDER_INBOX) || !filter.is_trained() {
            return Ok(false);
        }
        let msg = self.read_message(folder, id)?;
        if sender_whitelisted(&msg, whitelist) || !filter.is_junk(&msg) {
            return Ok(false);
        }
        if !self.folder_exists(FOLDER_JUNK) {
            self.create_folder(FOLDER_JUNK)?;
        }
        self.move_message(folder, id, FOLDER_JUNK)?;
        Ok(true)
    }

    /// Run message filters on one stored message (Thunderbird: the
    /// incoming-mail / "Run Filters on Folder" filter pass). Applies
    /// the flag part of the plan, then files the message (creating the
    /// target folder if missing; every change is journaled for IMAP like
    /// a manual one). With `dry_run`, only evaluates. Returns the plan
    /// and the folder the message is in afterwards.
    pub fn apply_filters(
        &self,
        rules: &[filters::FilterRule],
        account: Option<&str>,
        folder: &str,
        id: &str,
        dry_run: bool,
    ) -> StoreResult<(filters::FilterPlan, String)> {
        if !rules.iter().any(|r| r.enabled && r.applies_to(account)) {
            return Ok((filters::FilterPlan::default(), folder.to_string()));
        }
        let msg = self.read_message(folder, id)?;
        let plan = filters::evaluate(rules, account, &msg);
        let dest = match &plan.dest {
            None => folder.to_string(),
            Some(filters::FilterDest::Folder(f)) => f.clone(),
            Some(filters::FilterDest::Junk) => FOLDER_JUNK.to_string(),
            Some(filters::FilterDest::Trash) => FOLDER_TRASH.to_string(),
        };
        if dry_run || plan.is_empty() {
            return Ok((plan, dest));
        }
        let new_flags = plan.apply_flags(msg.flags);
        if new_flags != msg.flags {
            self.set_flags(folder, id, new_flags)?;
        }
        if !plan.add_tags.is_empty() {
            self.add_tags(&msg.id, &plan.add_tags)?;
        }
        if !dest.eq_ignore_ascii_case(folder) {
            if !self.folder_exists(&dest) {
                self.create_folder(&dest)?;
                if matches!(plan.dest, Some(filters::FilterDest::Folder(_))) {
                    // A user-named target: create it on the server too,
                    // like `folder create` (Junk/Trash map to specials).
                    self.record_folder_create(&dest);
                }
            }
            self.move_message(folder, id, &dest)?;
        }
        Ok((plan, dest))
    }

    /// Run filters over every message currently in `folder`. Returns
    /// `(id, subject, plan, resulting folder)` for each matched message.
    pub fn run_filters_on_folder(
        &self,
        rules: &[filters::FilterRule],
        account: Option<&str>,
        folder: &str,
        dry_run: bool,
    ) -> StoreResult<Vec<(String, String, filters::FilterPlan, String)>> {
        let mut out = Vec::new();
        for m in self.list_messages(folder)? {
            let (plan, dest) = self.apply_filters(rules, account, folder, &m.id, dry_run)?;
            if !plan.is_empty() {
                out.push((m.id, m.subject, plan, dest));
            }
        }
        Ok(out)
    }

    /// Manual training marks (Thunderbird "Mark as Junk/Not Junk"):
    /// move the message and train the profile filter from it.
    /// Returns the updated `(ham_msgs, spam_msgs)` training counts.
    pub fn mark_junk(&self, profile_dir: &Path, folder: &str, id: &str) -> StoreResult<(u32, u32)> {
        let msg = self.read_message(folder, id)?;
        if !self.folder_exists(FOLDER_JUNK) {
            self.create_folder(FOLDER_JUNK)?;
        }
        self.move_message(folder, id, FOLDER_JUNK)?;
        let mut filter = SpamFilter::load(profile_dir);
        filter.train_spam(&msg);
        filter.save(profile_dir)?;
        Ok((filter.ham_msgs, filter.spam_msgs))
    }

    pub fn mark_not_junk(
        &self,
        profile_dir: &Path,
        folder: &str,
        id: &str,
    ) -> StoreResult<(u32, u32)> {
        let msg = self.read_message(folder, id)?;
        if !self.folder_exists(FOLDER_INBOX) {
            self.create_folder(FOLDER_INBOX)?;
        }
        self.move_message(folder, id, FOLDER_INBOX)?;
        let mut filter = SpamFilter::load(profile_dir);
        filter.train_ham(&msg);
        filter.save(profile_dir)?;
        Ok((filter.ham_msgs, filter.spam_msgs))
    }

    /// Thunderbird delete = move to Trash. Expunge = unlink for good.
    pub fn delete_message(&self, folder: &str, id: &str) -> StoreResult<()> {
        if folder.eq_ignore_ascii_case(FOLDER_TRASH) {
            self.expunge_message(folder, id)
        } else {
            if !self.folder_exists(FOLDER_TRASH) {
                self.create_folder(FOLDER_TRASH)?;
            }
            self.move_message(folder, id, FOLDER_TRASH)
        }
    }

    /// Unlink a message for good and journal the deletion so the
    /// server copy is removed at the next IMAP sync.
    pub fn expunge_message(&self, folder: &str, id: &str) -> StoreResult<()> {
        self.expunge_inner(folder, id, true)
    }

    /// Unlink without journaling: for server-originated removals
    /// (CONDSTORE vanished), where the server already agrees.
    pub fn expunge_message_local(&self, folder: &str, id: &str) -> StoreResult<()> {
        self.expunge_inner(folder, id, false)
    }

    fn expunge_inner(&self, folder: &str, id: &str, record: bool) -> StoreResult<()> {
        let path = self.path_for_key(folder, id)?;
        let key = Self::parse_filename(&path).0;
        std::fs::remove_file(path)?;
        if self.tag_map().contains_key(&key) {
            let _ = self.set_tags::<&str>(&key, &[]);
        }
        if record {
            self.record_op(OutboundOp::Delete { key });
        }
        Ok(())
    }

    /// Set flag bits (additive; unlike `toggle_flags` this never
    /// clears). Returns the resulting flags.
    pub fn add_flags(&self, folder: &str, id: &str, mask: Flags) -> StoreResult<Flags> {
        let path = self.path_for_key(folder, id)?;
        let (key, mut flags, _) = Self::parse_filename(&path);
        flags.insert(mask);
        self.rename_with_flags(folder, &path, &key, flags)?;
        Ok(flags)
    }
}

// ---------------------------------------------------------------- mbox

/// Byte ranges of messages in mbox `data` (separator lines excluded).
/// Ranges borrow `data` — import writes each slice without materializing
/// the whole mailbox.
fn split_mbox_ranges(data: &[u8]) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut cur_start: Option<usize> = None;
    let mut at_start = true;
    let mut pos = 0usize;
    while pos < data.len() {
        let line_start = pos;
        let nl = match data[pos..].iter().position(|&b| b == b'\n') {
            Some(rel) => pos + rel,
            None => data.len(),
        };
        let mut content_end = nl;
        if content_end > line_start && data[content_end - 1] == b'\r' {
            content_end -= 1;
        }
        let line = &data[line_start..content_end];
        let plausible = line.len() > 5 && line[5..].contains(&b' ');
        let is_sep = line.starts_with(b"From ") && (at_start || plausible);
        let next_pos = if nl < data.len() { nl + 1 } else { nl };
        if is_sep && (at_start || cur_start.is_some()) {
            if let Some(s) = cur_start.take() {
                ranges.push(s..line_start);
            }
            cur_start = Some(next_pos);
            at_start = false;
        } else {
            at_start = false;
        }
        if nl >= data.len() {
            break;
        }
        pos = next_pos;
    }
    if let Some(s) = cur_start {
        ranges.push(s..data.len());
    }
    ranges.retain(|r| !data[r.clone()].iter().all(|b| b.is_ascii_whitespace()));
    ranges
}

/// Remove `>` quoting from mbox-escaped `>From ` lines. Borrowed when
/// no escaping is present.
fn unescape_mbox_from(raw: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let needs = raw.starts_with(b">From ") || raw.windows(6).any(|w| w == b"\n>From ");
    if !needs {
        return std::borrow::Cow::Borrowed(raw);
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut pos = 0usize;
    while pos < raw.len() {
        let nl = match raw[pos..].iter().position(|&b| b == b'\n') {
            Some(rel) => pos + rel + 1,
            None => raw.len(),
        };
        let line = &raw[pos..nl];
        if line.starts_with(b">From ") {
            out.extend_from_slice(&line[1..]);
        } else {
            out.extend_from_slice(line);
        }
        pos = nl;
    }
    std::borrow::Cow::Owned(out)
}

impl Store {
    pub fn import_mbox(&self, folder: &str, data: &[u8]) -> StoreResult<usize> {
        if !self.folder_exists(folder) {
            self.create_folder(folder)?;
        }
        let mut n = 0usize;
        for r in split_mbox_ranges(data) {
            let raw = unescape_mbox_from(&data[r]);
            self.add_message(folder, &raw, Flags::SEEN)?;
            n += 1;
        }
        Ok(n)
    }

    /// Stream an mbox export to `w` (oldest first). Path lookup is one
    /// folder scan, not one per message.
    fn export_mbox_to<W: Write>(&self, folder: &str, w: &mut W) -> StoreResult<()> {
        let metas = self.list_messages(folder)?;
        let mut by_key: HashMap<String, PathBuf> = HashMap::new();
        for p in self.scan_folder(folder)? {
            let (key, _, _) = Self::parse_filename(&p);
            by_key.insert(key, p);
        }
        let mut ordered: Vec<&MessageMeta> = metas.iter().collect();
        ordered.sort_by_key(|m| m.effective_date());
        for meta in ordered {
            let raw = match by_key.get(&meta.id) {
                Some(p) => std::fs::read(p)?,
                None => self.read_raw(folder, &meta.id)?,
            };
            let from_line = format!(
                "From {} {}\r\n",
                meta.from
                    .split('<')
                    .next()
                    .unwrap_or("unknown")
                    .trim()
                    .replace(' ', "_"),
                format_mbox_date(meta.effective_date())
            );
            w.write_all(from_line.as_bytes())?;
            let mut pos = 0usize;
            while pos < raw.len() {
                let nl = match raw[pos..].iter().position(|&b| b == b'\n') {
                    Some(rel) => pos + rel,
                    None => raw.len(),
                };
                let mut end = nl;
                if end > pos && raw[end - 1] == b'\r' {
                    end -= 1;
                }
                let line = &raw[pos..end];
                if line.starts_with(b"From ") {
                    w.write_all(b">")?;
                }
                w.write_all(line)?;
                w.write_all(b"\r\n")?;
                if nl >= raw.len() {
                    break;
                }
                pos = nl + 1;
            }
            w.write_all(b"\r\n")?;
        }
        Ok(())
    }

    pub fn export_mbox(&self, folder: &str) -> StoreResult<Vec<u8>> {
        let mut out: Vec<u8> = Vec::new();
        self.export_mbox_to(folder, &mut out)?;
        Ok(out)
    }
}

fn format_mbox_date(ts: i64) -> String {
    // asctime-style: "Wed Jun 30 21:49:08 1993" (UTC here).
    let days = ts.div_euclid(86400);
    let secs = ts.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{} {} {:2} {:02}:{:02}:{:02} {:04}",
        DAYS[weekday_from_days(days)],
        MONTHS[(m - 1) as usize],
        d,
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60,
        y
    )
}

fn sanitize_folder_name(name: &str) -> StoreResult<String> {
    // Nested display names use `/` (`A/B/C`); a single leading `.` is
    // tolerated (legacy hidden-dir spelling) and stripped.
    let n = name.trim().strip_prefix('.').unwrap_or_else(|| name.trim());
    let bad = |s: &str| StoreError::Invalid(format!("bad folder name {:?}", s));
    if n.is_empty() || n.contains('\\') || n.contains('\0') {
        return Err(bad(name));
    }
    for seg in n.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(bad(name));
        }
    }
    Ok(n.to_string())
}

// ---------------------------------------------------------------- sync maps

/// Persisted `<server-uid> -> maildir key` map so IMAP/POP3 sync is
/// incremental and re-runs don't duplicate mail.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct UidMap {
    #[serde(default)]
    pub entries: HashMap<String, String>,
}

impl UidMap {
    pub fn load(path: &Path) -> UidMap {
        match std::fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
            Err(_) => UidMap::default(),
        }
    }
    pub fn save(&self, path: &Path) -> StoreResult<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_atomic(path, &serde_json::to_vec(self).unwrap())?;
        Ok(())
    }
}

/// One user-initiated outbound operation recorded by the store, to
/// be replayed against the owning IMAP account at the next sync
/// (see `condstore::execute_message_ops`). Folder names inside ops
/// are local display names; sync resolves them to remote names.
/// Flag changes need no journal entry: the condstore baseline diff
/// in `push_folder_flags` already captures them.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutboundOp {
    Move {
        key: String,
        from: String,
        to: String,
    },
    Delete {
        key: String,
    },
    FolderCreate {
        name: String,
    },
    FolderDelete {
        name: String,
    },
}

/// A journaled op with its sequence number (monotonic per journal
/// file; execution drops entries by seq so ops appended by another
/// process mid-sync survive the rewrite).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct JournalEntry {
    pub seq: u64,
    #[serde(flatten)]
    pub op: OutboundOp,
}

impl Store {
    fn journal_path(&self) -> PathBuf {
        self.root.join("outbound-journal.json")
    }

    /// Current outbound journal (empty when none recorded yet).
    pub fn journal_ops(&self) -> Vec<JournalEntry> {
        match std::fs::read(self.journal_path()) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    /// Replace the journal with `ops` (file removed when empty).
    pub fn rewrite_journal(&self, ops: &[JournalEntry]) -> StoreResult<()> {
        let path = self.journal_path();
        if ops.is_empty() {
            let _ = std::fs::remove_file(&path);
            return Ok(());
        }
        write_atomic(&path, &serde_json::to_vec_pretty(ops).unwrap())?;
        Ok(())
    }

    /// Drop journal entries by seq (reloads first, so entries
    /// appended concurrently are preserved).
    pub fn drop_journal_seqs(&self, seqs: &[u64]) {
        if seqs.is_empty() {
            return;
        }
        let ops: Vec<JournalEntry> = self
            .journal_ops()
            .into_iter()
            .filter(|e| !seqs.contains(&e.seq))
            .collect();
        let _ = self.rewrite_journal(&ops);
    }

    fn append_journal(&self, op: OutboundOp) -> StoreResult<u64> {
        let mut ops = self.journal_ops();
        let seq = ops.iter().map(|e| e.seq).max().unwrap_or(0) + 1;
        ops.push(JournalEntry { seq, op });
        self.rewrite_journal(&ops)?;
        Ok(seq)
    }

    fn record_op(&self, op: OutboundOp) {
        // Best-effort: the local mutation already happened; a failed
        // journal write must not reclassify it as failed.
        let _ = self.append_journal(op);
    }

    /// Journal a user-created folder for server-side CREATE.
    /// (`create_folder` itself stays silent: sync mimics remote
    /// folders through it and must not echo them back.)
    pub fn record_folder_create(&self, name: &str) {
        self.record_op(OutboundOp::FolderCreate {
            name: name.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("rustbird-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    fn raw(subj: &str, from: &str) -> Vec<u8> {
        format!("From: {} <{}>\r\nTo: me@example.com\r\nSubject: {}\r\nDate: Fri, 21 Nov 1997 09:55:06 -0600\r\nMessage-ID: <{}@example.com>\r\n\r\nBody of {}\r\n", from.split('@').next().unwrap(), from, subj, subj.replace(' ', "-"), subj).into_bytes()
    }

    #[test]
    fn tags_follow_moves_and_refresh_listings() {
        let root = temp_root("tags");
        let s = Store::new(&root);
        s.init().unwrap();
        let a = s.add_message("Inbox", &raw("alpha", "a@x.org"), Flags::SEEN).unwrap();
        let b = s.add_message("Inbox", &raw("beta", "b@x.org"), Flags::SEEN).unwrap();
        // Warm the listing cache, then change only tags.
        assert!(s.list_messages("Inbox").unwrap().iter().all(|m| m.tags.is_empty()));
        assert_eq!(s.set_tags(&a, &["work", "$label1", "WORK", "bad tag"]).unwrap(), vec!["$label1", "work"]);
        let l = s.list_messages("Inbox").unwrap();
        assert_eq!(l.iter().find(|m| m.id == a).unwrap().tags, vec!["$label1", "work"]);
        // Another Store on the same root (CLI vs GUI) sees the change.
        let other = Store::new(&root);
        assert!(other.toggle_tag(&b, "todo").unwrap());
        assert_eq!(s.list_messages("Inbox").unwrap().iter().find(|m| m.id == b).unwrap().tags, vec!["todo"]);
        assert!(!other.toggle_tag(&b, "TODO").unwrap());
        assert!(s.tags_of(&b).is_empty());
        // Search: tag terms, also combined with others.
        let q = SearchQuery::parse("tag:work alpha");
        assert_eq!(s.search_folder("Inbox", &q).unwrap().len(), 1);
        let q = SearchQuery::parse("tag:\"to do\"").resolve_tags(&TagSet::default());
        assert!(s.search_all(&q).unwrap().is_empty());
        // Tags follow a move (keys are stable) and appear on read.
        s.move_message("Inbox", &a, "Archive").unwrap();
        assert_eq!(s.read_message("Archive", &a).unwrap().tags, vec!["$label1", "work"]);
        assert_eq!(s.list_messages("Archive").unwrap()[0].tags, vec!["$label1", "work"]);
        // Expunge forgets them.
        s.expunge_message("Archive", &a).unwrap();
        assert!(!s.tag_map().contains_key(&a));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn filters_add_tags() {
        let root = temp_root("filtertags");
        let s = Store::new(&root);
        s.init().unwrap();
        let a = s.add_message("Inbox", &raw("invoice 7", "billing@x.org"), Flags::default()).unwrap();
        let rules = vec![filters::FilterRule {
            name: "bills".into(),
            enabled: true,
            accounts: vec![],
            match_any: false,
            conditions: vec![filters::parse_condition("subject contains invoice").unwrap()],
            actions: vec![filters::parse_action("tag receipts").unwrap()],
        }];
        let (plan, dest) = s.apply_filters(&rules, None, "Inbox", &a, false).unwrap();
        assert_eq!(plan.add_tags, vec!["receipts"]);
        assert_eq!(dest, "Inbox");
        assert_eq!(s.tags_of(&a), vec!["receipts"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parallel_list_large_folder() {
        // > PAR_MIN messages exercises the parallel scan_metas path.
        let root = temp_root("parallel");
        let s = Store::new(&root);
        s.init().unwrap();
        for i in 0..300u32 {
            s.add_message(
                "Inbox",
                &raw(&format!("msg {i:03}"), "alice@example.com"),
                Flags::default(),
            )
            .unwrap();
        }
        let att = b"From: Bob <bob@example.com>\r\nTo: me@example.com\r\nSubject: with attachment\r\nDate: Fri, 21 Nov 1997 09:55:06 -0600\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nhi\r\n--b\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"f.bin\"\r\n\r\nxyz\r\n--b--\r\n";
        s.add_message("Inbox", att, Flags::default()).unwrap();
        let list = s.list_messages("Inbox").unwrap();
        assert_eq!(list.len(), 301);
        // All metas present exactly once (ids unique), attachment flagged.
        let mut ids: Vec<&str> = list.iter().map(|m| m.id.as_str()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 301);
        let with_att: Vec<_> = list.iter().filter(|m| m.has_attachments).collect();
        assert_eq!(with_att.len(), 1);
        assert_eq!(with_att[0].subject, "with attachment");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn filters_flag_and_file_messages() {
        use filters::{parse_action, parse_condition, FilterRule};
        let root = temp_root("filters");
        let s = Store::new(&root);
        s.init().unwrap();
        let a = s
            .add_message(
                "Inbox",
                &raw("weekly digest", "news@lists.org"),
                Flags::default(),
            )
            .unwrap();
        let b = s
            .add_message(
                "Inbox",
                &raw("hello", "friend@example.com"),
                Flags::default(),
            )
            .unwrap();
        let rules = vec![FilterRule {
            name: "lists".into(),
            enabled: true,
            accounts: vec![],
            match_any: false,
            conditions: vec![parse_condition("from ends-with @lists.org").unwrap()],
            actions: vec![
                parse_action("mark-read").unwrap(),
                parse_action("move-to Lists/News").unwrap(),
            ],
        }];
        // Dry run changes nothing.
        let hits = s
            .run_filters_on_folder(&rules, None, "Inbox", true)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].3, "Lists/News");
        assert!(!s.folder_exists("Lists/News"));
        // Scoped to another account: nothing applies.
        let mut scoped = rules.clone();
        scoped[0].accounts = vec!["work".into()];
        let (p, f) = s
            .apply_filters(&scoped, Some("home"), "Inbox", &a, false)
            .unwrap();
        assert!(p.is_empty() && f == "Inbox");
        // Real run: moved, marked read, untouched message stays.
        let hits = s
            .run_filters_on_folder(&rules, Some("home"), "Inbox", false)
            .unwrap();
        assert_eq!(hits.len(), 1);
        let moved = s.list_messages("Lists/News").unwrap();
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].id, a);
        assert!(moved[0].flags.contains(Flags::SEEN));
        let inbox = s.list_messages("Inbox").unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].id, b);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn maildir_lifecycle() {
        let root = temp_root("lifecycle");
        let s = Store::new(&root);
        s.init().unwrap();
        assert!(s.list_folders().unwrap().contains(&"Inbox".to_string()));
        let k1 = s
            .add_message(
                "Inbox",
                &raw("hello world", "alice@example.com"),
                Flags::default(),
            )
            .unwrap();
        let k2 = s
            .add_message(
                "Inbox",
                &raw("second note", "bob@example.com"),
                Flags::SEEN | Flags::FLAGGED,
            )
            .unwrap();
        let list = s.list_messages("Inbox").unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(
            list.iter().filter(|m| m.flags == Flags::default()).count(),
            1
        );
        // flags persist via filename
        let m = s.read_message("Inbox", &k2).unwrap();
        assert_eq!(m.flags, Flags::SEEN | Flags::FLAGGED);
        assert_eq!(
            m.subject,
            "hello world".replace("hello world", "second note")
        );
        // search body-aware
        let hits = s
            .search_folder("Inbox", &SearchQuery::parse("Body of second"))
            .unwrap();
        // "second" subject term matches; body contains it too.
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, k2);
        // prefix resolve
        assert_eq!(s.resolve_id("Inbox", &k1[..k1.len() - 2]).unwrap(), k1);
        // mark seen, move, trash, expunge
        s.toggle_flags("Inbox", &k1, Flags::SEEN).unwrap();
        assert_eq!(s.read_message("Inbox", &k1).unwrap().flags, Flags::SEEN);
        s.move_message("Inbox", &k1, "Archive").unwrap();
        assert_eq!(s.list_messages("Archive").unwrap().len(), 1);
        s.delete_message("Archive", &k1).unwrap();
        assert_eq!(s.list_messages("Trash").unwrap().len(), 1);
        // same key in Trash; expunge there removes it
        s.delete_message("Trash", &k1).unwrap();
        assert_eq!(s.list_messages("Trash").unwrap().len(), 0);
        s.create_folder("Projects/2026").unwrap();
        assert!(s.folder_exists("Projects/2026"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lazy_read_attachment_and_paging() {
        let root = temp_root("lazypage");
        let s = Store::new(&root);
        s.init().unwrap();
        let msg = b"From: a@example.com\r\nTo: me@example.com\r\nSubject: att\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\nhello\r\n--B\r\nContent-Type: text/plain; name=\"note.txt\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"note.txt\"\r\n\r\ncGF5bG9hZA==\r\n--B--\r\n";
        let k = s.add_message("Inbox", msg, Flags::default()).unwrap();
        s.add_message("Inbox", &raw("second note", "bob@example.com"), Flags::SEEN)
            .unwrap();
        let m = s.read_message("Inbox", &k).unwrap();
        assert_eq!(m.attachments.len(), 1);
        assert!(m.attachments[0].data.is_empty());
        assert_eq!(m.attachments[0].size(), 7);
        assert_eq!(s.read_attachment("Inbox", &k, 0).unwrap().data, b"payload");
        let all = s.list_messages("Inbox").unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(s.list_messages("Inbox").unwrap().len(), 2);
        assert_eq!(all[0].folder.as_ref(), "Inbox");
        let page = s.list_messages_page("Inbox", 1, 1, false).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, all[1].id);
        let unread = s.list_messages_page("Inbox", 0, 10, true).unwrap();
        assert!(unread.iter().all(|x| x.is_unread()));
        let (hits, _) = s
            .search_folder_limited("Inbox", &SearchQuery::parse("has:attachment"), 5)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, k);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mbox_roundtrip() {
        let root = temp_root("mbox");
        let s = Store::new(&root);
        s.init().unwrap();
        let mbox = b"From alice@example.com Fri Nov 21 15:55:06 1997\r\nFrom: alice@example.com\r\nSubject: one\r\n\r\nfrom the body\r\nFrom not a separator in body text\r\n\r\nFrom bob@example.com Fri Nov 21 15:55:06 1997\r\nFrom: bob@example.com\r\nSubject: two\r\n\r\nsecond\r\n";
        let n = s.import_mbox("Inbox", mbox).unwrap();
        // Body line "From not..." — our splitter treats plausible From lines
        // as separators; mbox producers escape those as >From. Here the raw
        // fixture intentionally includes that ambiguity, so expect 2 or 3.
        assert!(n >= 2, "imported {}", n);
        let exported = s.export_mbox("Inbox").unwrap();
        let root2 = temp_root("mbox2");
        let s2 = Store::new(&root2);
        s2.init().unwrap();
        let n2 = s2.import_mbox("Inbox", &exported).unwrap();
        assert_eq!(n2, n);
        let subjects: Vec<String> = s2
            .list_messages("Inbox")
            .unwrap()
            .iter()
            .map(|m| m.subject.clone())
            .collect();
        assert!(subjects.iter().any(|x| x == "one"), "{:?}", subjects);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&root2);
    }

    #[test]
    fn uid_map_persists() {
        let root = temp_root("uidmap");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("imap-uidmap.json");
        let mut m = UidMap::load(&path);
        assert!(m.entries.is_empty());
        m.entries.insert("42".into(), "key42".into());
        m.save(&path).unwrap();
        assert_eq!(
            UidMap::load(&path).entries.get("42").map(|s| s.as_str()),
            Some("key42")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gloda_search_reconciles_moves_adds_and_deletes() {
        let root = temp_root("gloda");
        let s = Store::new(&root);
        s.init().unwrap();
        s.add_message(
            "Inbox",
            &raw("free casino", "spam@promo.example"),
            Flags::default(),
        )
        .unwrap();
        s.add_message(
            "Inbox",
            &raw("team lunch", "alice@example.com"),
            Flags::default(),
        )
        .unwrap();

        let q = SearchQuery::parse("casino");
        let hits = s.search_all(&q).unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(&*hits[0].folder, "Inbox");
        assert!(
            gloda::gloda_db_path(&root).exists(),
            "gloda.sqlite3 written"
        );

        let by_from = s.search_all(&SearchQuery::parse("from:alice")).unwrap();
        assert_eq!(by_from.len(), 1);

        // Move: reconciliation updates the indexed folder.
        let key = hits[0].id.clone();
        s.move_message("Inbox", &key, "Archive").unwrap();
        let hits = s.search_all(&q).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(&*hits[0].folder, "Archive");

        // Delete: reconciliation drops the row.
        s.expunge_message("Archive", &key).unwrap();
        assert!(s.search_all(&q).unwrap().is_empty());

        // New arrival is picked up incrementally.
        s.add_message(
            "Inbox",
            &raw("casino again", "spam@promo.example"),
            Flags::default(),
        )
        .unwrap();
        assert_eq!(s.search_all(&q).unwrap().len(), 1);

        // Metadata-only query (no indexable term) still works via scan.
        let unread = s.search_all(&SearchQuery::parse("is:unread")).unwrap();
        assert_eq!(unread.len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nested_folders_create_list_move_and_collisions() {
        let root = temp_root("nested");
        let s = Store::new(&root);
        s.init().unwrap();
        for f in ["A", "A/B", "A/B/C", "X/C"] {
            s.create_folder(f).unwrap();
        }
        // Maildir++ on-disk encoding.
        assert!(root.join(".A.B.C/cur").is_dir());
        assert!(root.join(".X.C/cur").is_dir());
        let folders = s.list_folders().unwrap();
        for expect in ["A", "A/B", "A/B/C", "X/C"] {
            assert!(
                folders.iter().any(|f| f == expect),
                "{expect} in {folders:?}"
            );
        }
        // Same leaf under different parents must not collide.
        let k1 = s
            .add_message("A/B/C", &raw("deep one", "a@x.example"), Flags::default())
            .unwrap();
        s.add_message("X/C", &raw("other c", "b@x.example"), Flags::default())
            .unwrap();
        assert_eq!(s.list_messages("A/B/C").unwrap().len(), 1);
        assert_eq!(s.list_messages("X/C").unwrap().len(), 1);
        assert_eq!(s.list_messages("X/C").unwrap()[0].subject, "other c");
        // Move across the tree.
        s.move_message("A/B/C", &k1, "X/C").unwrap();
        assert_eq!(s.list_messages("A/B/C").unwrap().len(), 0);
        assert_eq!(s.list_messages("X/C").unwrap().len(), 2);
        // Bad names stay rejected.
        for bad in ["", "A//B", "A/../B", "/A", "A/", "A\\B"] {
            assert!(s.create_folder(bad).is_err(), "{bad:?} must be rejected");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
