// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's mailnews/local/ and
// mailnews/export mbox tools (MPL-2.0); see NOTICE.

//! rustbird-store: Parquet storage + mbox import/export.
//!
//! Each folder is one Apache Parquet file in `<root>`:
//! `Inbox.parquet` for Inbox, `.Name.parquet` for other folders
//! (nested folders use `.` for `/`, mirroring the old Maildir++ layout).
//! Every file has one row per message with the columns
//! `key` (string), `flags` (Maildir flag letters), `date` (unix seconds)
//! and `raw` (the full RFC 5322 message bytes).
//! Legacy Maildir folders (`cur/` + `new/`) are migrated on `init()`
//! and kept aside as `*.maildir-backup`.

use bytes::Bytes;
use parquet::basic::Compression;
use parquet::column::reader::{get_typed_column_reader, ColumnReader};
use parquet::column::writer::ColumnWriter;
use parquet::data_type::{ByteArray, ByteArrayType, Int64Type};
use parquet::errors::ParquetError;
use parquet::file::properties::WriterProperties;
use parquet::file::reader::{ChunkReader, FileReader, Length, RowGroupReader, SerializedFileReader};
use parquet::file::writer::SerializedFileWriter;
use parquet::record::Field;
use parquet::schema::parser::parse_message_type;
use rusqlite::OptionalExtension;
use rustbird_core::secure;
use serde::{Deserialize, Serialize};
use rustbird_core::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};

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

const PARQUET_SCHEMA: &str = "message mail {
  REQUIRED BINARY key;
  REQUIRED BINARY flags;
  REQUIRED INT64 date;
  REQUIRED BINARY raw;
}";

const PARQUET_ZERODUCK_SCHEMA: &str = "message mail {
  REQUIRED BINARY key;
  REQUIRED BINARY flags;
  REQUIRED INT64 date;
  REQUIRED BINARY raw;
  REQUIRED BINARY subject;
  REQUIRED BINARY from_addr;
  REQUIRED BINARY to_addr;
  REQUIRED BINARY cc_addr;
  REQUIRED BINARY message_id;
  REQUIRED INT64 internal_date;
}";

const STORE_KEY_FILE: &str = ".rustbird-key";
const ROTATION_MARKER_FILE: &str = ".rustbird-rotating";
const ROTATION_BACKUP_TAG: &str = ".rotold-";
const RAW_MAGIC: &[u8] = b"RBENC1\0";
const RAW_MAGIC_AES128: &[u8] = b"RBENC2\0";
const ROTATION_META_FILE: &str = ".rustbird-rotation.json";
/// Per-folder Parquet layout used for fast single-message reads.  Row groups
/// stay small and the raw column uses bounded pages so skipping to one row
/// only decompresses one small page instead of a whole folder.
const PARQUET_ROW_GROUP_ROWS: usize = 64;
const PARQUET_PAGE_BYTES: usize = 128 * 1024;
const PARQUET_WRITE_BATCH: usize = 16;
/// Keep parsed Parquet readers (footer metadata + key index) for the folders
/// currently being browsed. Re-parsing a footer per message is the difference
/// between instant paging and a visible stall on multi-GB mailboxes.
const PARQUET_READER_CACHE_CAP: usize = 8;

fn parquet_writer_properties() -> WriterProperties {
    WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .set_data_page_size_limit(PARQUET_PAGE_BYTES)
        .set_write_batch_size(PARQUET_WRITE_BATCH)
        // The key index is built by the store itself, so Parquet predicate
        // metadata is not needed.  In particular, plain min/max statistics on
        // the encrypted `raw` column would copy the smallest and largest whole
        // messages into every row group's footer (tens of MB for a large
        // mailbox), making every new reader parse megabytes of metadata.
        .set_dictionary_enabled(false)
        .set_statistics_enabled(parquet::file::properties::EnabledStatistics::None)
        .set_offset_index_disabled(true)
        .build()
}

fn encryption_mode_label(mode: EncryptionMode) -> &'static str {
    match mode {
        EncryptionMode::None => "None (plain text)",
        EncryptionMode::Aes128Gcm => "AES-128-GCM",
        EncryptionMode::Aes256Gcm => "AES-256-GCM",
    }
}

/// Details of the most recent key rotation, persisted in the store root.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct RotationMeta {
    pub last_rotated: i64,
    pub mode: String,
    /// "envelope" (rewrap DEK only) or "rewrite" (re-encrypt every folder).
    pub kind: String,
    pub folders: usize,
    pub messages: usize,
    pub bytes: u64,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, Default)]
struct RotationProgressInner {
    rewrite: bool,
    total_folders: usize,
    done_folders: usize,
    total_messages: usize,
    done_messages: usize,
    total_bytes: u64,
    done_bytes: u64,
    current_folder: String,
    stage: String,
    started: Option<std::time::Instant>,
    finished: bool,
    error: Option<String>,
}

/// Live progress of a key rotation or full re-encryption pass, safe to
/// share across the UI and worker thread.
#[derive(Clone, Debug, Default)]
pub struct KeyRotationProgress {
    inner: Arc<Mutex<RotationProgressInner>>,
}

impl KeyRotationProgress {
    fn new(rewrite: bool, total_folders: usize, total_messages: usize, total_bytes: u64) -> Self {
        let p = Self::default();
        {
            let mut g = p.inner.lock().unwrap_or_else(|x| x.into_inner());
            g.rewrite = rewrite;
            g.total_folders = total_folders;
            g.total_messages = total_messages;
            g.total_bytes = total_bytes;
            g.started = Some(std::time::Instant::now());
            g.stage = if rewrite {
                "Starting full rewrite".into()
            } else {
                "Rewrapping data key".into()
            };
        }
        p
    }
    pub fn snapshot(&self) -> KeyRotationProgressSnapshot {
        let g = self.inner.lock().unwrap_or_else(|x| x.into_inner());
        let elapsed = g
            .started
            .map(|s| s.elapsed().as_millis() as u64)
            .unwrap_or(0);
        KeyRotationProgressSnapshot {
            rewrite: g.rewrite,
            total_folders: g.total_folders,
            done_folders: g.done_folders,
            total_messages: g.total_messages,
            done_messages: g.done_messages,
            total_bytes: g.total_bytes,
            done_bytes: g.done_bytes,
            current_folder: g.current_folder.clone(),
            stage: g.stage.clone(),
            elapsed_ms: elapsed,
            finished: g.finished,
            error: g.error.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct KeyRotationProgressSnapshot {
    pub rewrite: bool,
    pub total_folders: usize,
    pub done_folders: usize,
    pub total_messages: usize,
    pub done_messages: usize,
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub current_folder: String,
    pub stage: String,
    pub elapsed_ms: u64,
    pub finished: bool,
    pub error: Option<String>,
}

/// Scope of stored mail for confirmation dialogs.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct EncryptionScope {
    pub folders: usize,
    pub messages: usize,
    pub bytes: u64,
}

/// On-disk layout used for folder files. Choosing a format immediately
/// converts every folder atomically via [`Store::convert_storage_format`] and
/// removes other format files; legacy folders in another format remain
/// readable until converted.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub enum StorageFormat {
    /// One compressed Apache Parquet file per folder without extra columns.
    #[serde(alias = "parquet")]
    Parquet,
    /// A folder per mail folder with one .eml file per message (fastest
    /// single-message reads and writes, Thunderbird Maildir-like).
    #[serde(alias = "folder")]
    Folder,
    /// One mbox file per folder (Thunderbird's classic local format).
    #[serde(alias = "mbox")]
    Mbox,
    /// One SQLite database file per folder (fast indexed reads/writes).
    #[serde(alias = "sqlite")]
    Sqlite,
    /// Parquet with parsed header columns (subject/from/to/cc/message id)
    /// so analytical Parquet readers such as ZeroDuck can run SQL over mail
    /// without decoding raw rows.
    #[default]
    #[serde(
        alias = "ParquetDuckDb",
        alias = "parquet-duckdb",
        alias = "parquet+duckdb",
        alias = "duckdb",
        alias = "duckdb-parquet",
        alias = "parquet-zeroduck",
        alias = "parquet+zeroduck",
        alias = "zeroduck",
        alias = "zeroduck-parquet"
    )]
    ParquetZeroDuck,
    /// Content-addressed, losslessly compressed blob file per folder:
    /// identical messages share one compressed blob.
    #[serde(
        alias = "cas",
        alias = "cas+recompression",
        alias = "cas-lossless-recompression"
    )]
    Cas,
}

impl StorageFormat {
    fn code(self) -> u8 {
        match self {
            StorageFormat::Parquet => 0,
            StorageFormat::Folder => 1,
            StorageFormat::Mbox => 2,
            StorageFormat::Sqlite => 3,
            StorageFormat::ParquetZeroDuck => 4,
            StorageFormat::Cas => 5,
        }
    }
    fn from_code(code: u8) -> Self {
        match code {
            0 => StorageFormat::Parquet,
            1 => StorageFormat::Folder,
            2 => StorageFormat::Mbox,
            3 => StorageFormat::Sqlite,
            5 => StorageFormat::Cas,
            _ => StorageFormat::ParquetZeroDuck,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EncryptionMode {
    None,
    Aes128Gcm,
    #[default]
    Aes256Gcm,
}

impl EncryptionMode {
    fn code(self) -> u8 {
        match self {
            EncryptionMode::None => 0,
            EncryptionMode::Aes128Gcm => 1,
            EncryptionMode::Aes256Gcm => 2,
        }
    }
    fn from_code(code: u8) -> Self {
        match code {
            0 => EncryptionMode::None,
            1 => EncryptionMode::Aes128Gcm,
            _ => EncryptionMode::Aes256Gcm,
        }
    }
}

fn pq_err(e: parquet::errors::ParquetError) -> StoreError {
    StoreError::Io(io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn generate_store_key() -> StoreResult<[u8; 32]> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut key = [0u8; 32];
    SystemRandom::new()
        .fill(&mut key)
        .map_err(|_| StoreError::Invalid("OS secure random generator unavailable".into()))?;
    Ok(key)
}

fn write_store_key_file(root: &Path, master: &[u8; 32], dek: &[u8; 32]) -> StoreResult<()> {
    std::fs::create_dir_all(root)?;
    let path = root.join(STORE_KEY_FILE);
    let tmp = root.join(format!(".rustbird-key.tmp-{}", unique_name()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(secure::encode_key_file(master, dek).as_bytes())?;
        f.sync_all()?;
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(StoreError::Io(e));
    }
    secure::restrict_file_permissions(&path);
    Ok(())
}

fn remove_disk_path(path: &Path) {
    if path.is_dir() {
        let _ = std::fs::remove_dir_all(path);
    } else if path.exists() {
        let _ = std::fs::remove_file(path);
    }
}

/// Finish or roll back an interrupted key rotation left by a crash. The
/// marker records the key file being rolled to: if the live key file already
/// contains that data key the new folders are live and old backups are
/// discarded; otherwise the backups are restored under the old key.
fn recover_interrupted_rotation(root: &Path) {
    let marker = root.join(ROTATION_MARKER_FILE);
    let Ok(bytes) = std::fs::read(&marker) else {
        return;
    };
    let Some((_, new_dek)) = secure::decode_key_file(&bytes) else {
        let _ = std::fs::remove_file(&marker);
        return;
    };
    let current_dek = std::fs::read(root.join(STORE_KEY_FILE))
        .ok()
        .and_then(|b| secure::decode_key_file(&b))
        .map(|(_, dek)| dek);
    let completed = current_dek == Some(new_dek);
    if let Ok(rd) = std::fs::read_dir(root) {
        let entries: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        for path in entries {
            let Some(name) = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            let Some(idx) = name.rfind(ROTATION_BACKUP_TAG) else {
                continue;
            };
            let original = root.join(&name[..idx]);
            if completed {
                remove_disk_path(&path);
            } else {
                remove_disk_path(&original);
                let _ = std::fs::rename(&path, &original);
            }
        }
    }
    let _ = std::fs::remove_file(&marker);
}

fn load_or_create_keys(root: &Path) -> ([u8; 32], [u8; 32]) {
    let path = root.join(STORE_KEY_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let Some((master, dek)) = secure::decode_key_file(&bytes) else {
                panic!(
                    "mail store key file {} is invalid (expected a v2 key file or 64 hex characters); refusing to overwrite it",
                    path.display()
                );
            };
            let is_v2 = std::str::from_utf8(&bytes)
                .map(|t| t.trim_start().starts_with("v2 "))
                .unwrap_or(false);
            if !is_v2 {
                // Legacy single-key profile: keep the same data key (so
                // existing rows stay readable) and wrap it with the legacy
                // key as master in the v2 format.
                let _ = write_store_key_file(root, &master, &dek);
            }
            return (master, dek);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => panic!("cannot read mail store key file {}: {}", path.display(), e),
    }
    std::fs::create_dir_all(root).unwrap_or_else(|e| {
        panic!(
            "cannot create mail store directory {}: {}",
            root.display(),
            e
        )
    });
    let master = generate_store_key()
        .unwrap_or_else(|e| panic!("cannot generate mail store master key: {}", e));
    let dek = generate_store_key()
        .unwrap_or_else(|e| panic!("cannot generate mail store data key: {}", e));
    if let Err(e) = write_store_key_file(root, &master, &dek) {
        if let Ok(bytes) = std::fs::read(&path) {
            if let Some(pair) = secure::decode_key_file(&bytes) {
                return pair;
            }
        }
        panic!(
            "cannot install mail store key file {}: {}",
            path.display(),
            e
        );
    }
    (master, dek)
}

fn seal_raw(
    alg: &'static ring::aead::Algorithm,
    key: &[u8],
    magic: &[u8],
    plain: &[u8],
) -> StoreResult<Vec<u8>> {
    use ring::aead;
    use ring::rand::{SecureRandom, SystemRandom};
    let mut nonce_bytes = [0u8; 12];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| StoreError::Invalid("random generator failed".into()))?;
    let unbound = aead::UnboundKey::new(alg, key)
        .map_err(|_| StoreError::Invalid("mail cipher init failed".into()))?;
    let sealing = aead::LessSafeKey::new(unbound);
    let nonce = aead::Nonce::assume_unique_for_key(nonce_bytes);
    let mut in_out = plain.to_vec();
    sealing
        .seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut in_out)
        .map_err(|_| StoreError::Invalid("mail encryption failed".into()))?;
    let mut out = Vec::with_capacity(magic.len() + 12 + in_out.len());
    out.extend_from_slice(magic);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&in_out);
    Ok(out)
}

fn encrypt_raw_mode(key: &[u8; 32], mode: EncryptionMode, plain: &[u8]) -> StoreResult<Vec<u8>> {
    use ring::aead;
    match mode {
        EncryptionMode::None => Ok(plain.to_vec()),
        EncryptionMode::Aes128Gcm => {
            seal_raw(&aead::AES_128_GCM, &key[..16], RAW_MAGIC_AES128, plain)
        }
        EncryptionMode::Aes256Gcm => seal_raw(&aead::AES_256_GCM, key, RAW_MAGIC, plain),
    }
}

fn decrypt_raw(key: &[u8; 32], data: &[u8]) -> StoreResult<Vec<u8>> {
    use ring::aead;
    let (alg, key_bytes, magic): (&'static aead::Algorithm, &[u8], &[u8]) =
        if data.starts_with(RAW_MAGIC) {
            (&aead::AES_256_GCM, &key[..], RAW_MAGIC)
        } else if data.starts_with(RAW_MAGIC_AES128) {
            (&aead::AES_128_GCM, &key[..16], RAW_MAGIC_AES128)
        } else {
            return Ok(data.to_vec());
        };
    let body = &data[magic.len()..];
    if body.len() < 12 + 16 {
        return Err(StoreError::Invalid("encrypted message is truncated".into()));
    }
    let mut nonce_bytes = [0u8; 12];
    nonce_bytes.copy_from_slice(&body[..12]);
    let mut in_out = body[12..].to_vec();
    let unbound = aead::UnboundKey::new(alg, key_bytes)
        .map_err(|_| StoreError::Invalid("mail cipher init failed".into()))?;
    let opening = aead::LessSafeKey::new(unbound);
    let nonce = aead::Nonce::assume_unique_for_key(nonce_bytes);
    let plain = opening
        .open_in_place(nonce, aead::Aad::empty(), &mut in_out)
        .map_err(|_| StoreError::Invalid("encrypted message cannot be unlocked".into()))?;
    Ok(plain.to_vec())
}

/// One stored message row.
#[derive(Clone, Debug)]
pub(crate) struct StoredMessage {
    pub(crate) key: String,
    pub(crate) flags: Flags,
    pub(crate) date: i64,
    pub(crate) raw: Vec<u8>,
}

type ZeroDuckMeta = (
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<i64>,
);
type FolderSearchResult = StoreResult<(Vec<MessageMeta>, bool)>;

fn write_parquet(
    path: &Path,
    rows: &[StoredMessage],
    key: Option<(&[u8; 32], EncryptionMode)>,
    zeroduck: bool,
) -> StoreResult<()> {
    let schema = Arc::new(
        parse_message_type(if zeroduck {
            PARQUET_ZERODUCK_SCHEMA
        } else {
            PARQUET_SCHEMA
        })
        .map_err(pq_err)?,
    );
    let props = Arc::new(parquet_writer_properties());
    let base_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "folder.parquet".into());
    let tmp = path.with_file_name(format!(".{}.{}.tmp", base_name, unique_name()));
    let res: StoreResult<()> = (|| {
        let file = std::fs::File::create(&tmp)?;
        let mut writer = SerializedFileWriter::new(file, schema, props).map_err(pq_err)?;
        for chunk in rows.chunks(PARQUET_ROW_GROUP_ROWS) {
            write_parquet_row_group(&mut writer, chunk, key, zeroduck)?;
        }
        writer.close().map_err(pq_err)?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Read only the requested string columns from a Parquet file, one column
/// chunk at a time. Avoids materializing the encrypted `raw` column for
/// metadata-only scans (flags, Message-ID backfill) on multi-GB folders.
fn write_parquet_row_group(
    writer: &mut SerializedFileWriter<std::fs::File>,
    rows: &[StoredMessage],
    key: Option<(&[u8; 32], EncryptionMode)>,
    zeroduck: bool,
) -> StoreResult<()> {
    if !rows.is_empty() {
        // Parse headers once for the optional ZeroDuck metadata columns;
        // each column below reuses the precomputed values.
        let zeroduck_meta: Option<ZeroDuckMeta> = if zeroduck {
            let mut subjects = Vec::with_capacity(rows.len());
            let mut froms = Vec::with_capacity(rows.len());
            let mut tos = Vec::with_capacity(rows.len());
            let mut ccs = Vec::with_capacity(rows.len());
            let mut mids = Vec::with_capacity(rows.len());
            let mut dates = Vec::with_capacity(rows.len());
            for r in rows {
                let head_end = rustbird_mime::header_block_end(&r.raw).min(r.raw.len());
                let m = rustbird_mime::parse_message_meta(&r.raw[..head_end]);
                subjects.push(m.subject.clone());
                froms.push(format_addresses(&m.from));
                tos.push(format_addresses(&m.to));
                ccs.push(format_addresses(&m.cc));
                mids.push(m.message_id.clone().unwrap_or_default());
                dates.push(m.date.unwrap_or(r.date));
            }
            Some((subjects, froms, tos, ccs, mids, dates))
        } else {
            None
        };
        let mut rg = writer.next_row_group().map_err(pq_err)?;
        let mut col_idx = 0usize;
        while let Some(mut col) = rg.next_column().map_err(pq_err)? {
            match col_idx {
                0 => {
                    let vals: Vec<ByteArray> = rows
                        .iter()
                        .map(|r| ByteArray::from(r.key.as_str()))
                        .collect();
                    match col.untyped() {
                        ColumnWriter::ByteArrayColumnWriter(w) => {
                            w.write_batch(&vals, None, None).map_err(pq_err)?;
                        }
                        _ => return Err(StoreError::Invalid("parquet key column type".into())),
                    }
                }
                1 => {
                    let flags: Vec<String> = rows.iter().map(|r| r.flags.to_maildir()).collect();
                    let vals: Vec<ByteArray> =
                        flags.iter().map(|f| ByteArray::from(f.as_str())).collect();
                    match col.untyped() {
                        ColumnWriter::ByteArrayColumnWriter(w) => {
                            w.write_batch(&vals, None, None).map_err(pq_err)?;
                        }
                        _ => return Err(StoreError::Invalid("parquet flags column type".into())),
                    }
                }
                2 => {
                    let vals: Vec<i64> = rows.iter().map(|r| r.date).collect();
                    match col.untyped() {
                        ColumnWriter::Int64ColumnWriter(w) => {
                            w.write_batch(&vals, None, None).map_err(pq_err)?;
                        }
                        _ => return Err(StoreError::Invalid("parquet date column type".into())),
                    }
                }
                3 => {
                    let stored: Vec<Vec<u8>> = rows
                        .iter()
                        .map(|r| match key {
                            Some((k, mode)) => encrypt_raw_mode(k, mode, &r.raw),
                            None => Ok(r.raw.clone()),
                        })
                        .collect::<StoreResult<Vec<_>>>()?;
                    let vals: Vec<ByteArray> = stored
                        .iter()
                        .map(|b| ByteArray::from(b.as_slice()))
                        .collect();
                    match col.untyped() {
                        ColumnWriter::ByteArrayColumnWriter(w) => {
                            w.write_batch(&vals, None, None).map_err(pq_err)?;
                        }
                        _ => return Err(StoreError::Invalid("parquet raw column type".into())),
                    }
                }
                4..=8 => {
                    let Some((subjects, froms, tos, ccs, mids, _)) = zeroduck_meta.as_ref() else {
                        return Err(StoreError::Invalid(
                            "parquet zeroduck metadata missing".into(),
                        ));
                    };
                    let strings: &Vec<String> = match col_idx {
                        4 => subjects,
                        5 => froms,
                        6 => tos,
                        7 => ccs,
                        _ => mids,
                    };
                    let vals: Vec<ByteArray> = strings
                        .iter()
                        .map(|v| ByteArray::from(v.as_str()))
                        .collect();
                    match col.untyped() {
                        ColumnWriter::ByteArrayColumnWriter(w) => {
                            w.write_batch(&vals, None, None).map_err(pq_err)?;
                        }
                        _ => {
                            return Err(StoreError::Invalid(
                                "parquet zeroduck metadata column type".into(),
                            ))
                        }
                    }
                }
                _ => {
                    let Some((_, _, _, _, _, dates)) = zeroduck_meta.as_ref() else {
                        return Err(StoreError::Invalid("parquet zeroduck date missing".into()));
                    };
                    match col.untyped() {
                        ColumnWriter::Int64ColumnWriter(w) => {
                            w.write_batch(dates, None, None).map_err(pq_err)?;
                        }
                        _ => {
                            return Err(StoreError::Invalid(
                                "parquet zeroduck date column type".into(),
                            ))
                        }
                    }
                }
            }
            col_idx += 1;
            col.close().map_err(pq_err)?;
        }
        rg.close().map_err(pq_err)?;
    }
    Ok(())
}

fn rewrite_parquet_streaming(
    path: &Path,
    additions: &[StoredMessage],
    flag_updates: &[(String, Flags)],
    remove_keys: &std::collections::HashSet<String>,
    store_key: &[u8; 32],
    key: Option<(&[u8; 32], EncryptionMode)>,
) -> StoreResult<()> {
    let old_file = std::fs::File::open(path)?;
    let old_reader = SerializedFileReader::new(old_file).map_err(pq_err)?;
    let zeroduck = old_reader
        .metadata()
        .file_metadata()
        .schema_descr()
        .columns()
        .iter()
        .any(|c| c.name() == "message_id");
    let schema = Arc::new(
        parse_message_type(if zeroduck {
            PARQUET_ZERODUCK_SCHEMA
        } else {
            PARQUET_SCHEMA
        })
        .map_err(pq_err)?,
    );
    let props = Arc::new(parquet_writer_properties());
    let base_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "folder.parquet".into());
    let tmp = path.with_file_name(format!(".{}.{}.tmp", base_name, unique_name()));
    let wanted: HashMap<&str, Flags> = flag_updates.iter().map(|(k, f)| (k.as_str(), *f)).collect();
    let res: StoreResult<()> = (|| {
        let file = std::fs::File::create(&tmp)?;
        let mut writer = SerializedFileWriter::new(file, schema, props).map_err(pq_err)?;
        let iter = old_reader.get_row_iter(None).map_err(pq_err)?;
        let mut chunk: Vec<StoredMessage> = Vec::with_capacity(PARQUET_ROW_GROUP_ROWS);
        for row in iter {
            let row = row.map_err(pq_err)?;
            let (mut k, mut fl, mut dt, mut raw_enc) =
                (String::new(), String::new(), 0i64, Vec::new());
            for (name, field) in row.get_column_iter() {
                match (name.as_str(), field) {
                    ("key", Field::Bytes(b)) => k = String::from_utf8_lossy(b.data()).into_owned(),
                    ("key", Field::Str(v)) => k = v.clone(),
                    ("flags", Field::Bytes(b)) => {
                        fl = String::from_utf8_lossy(b.data()).into_owned()
                    }
                    ("flags", Field::Str(v)) => fl = v.clone(),
                    ("date", Field::Long(v)) => dt = *v,
                    ("raw", Field::Bytes(b)) => raw_enc = b.data().to_vec(),
                    _ => {}
                }
            }
            if k.is_empty() || remove_keys.contains(&k) {
                continue;
            }
            let raw = decrypt_raw(store_key, &raw_enc)?;
            let flags = wanted
                .get(k.as_str())
                .copied()
                .unwrap_or_else(|| Flags::from_maildir(&fl));
            chunk.push(StoredMessage {
                key: k,
                flags,
                date: dt,
                raw,
            });
            if chunk.len() >= PARQUET_ROW_GROUP_ROWS {
                write_parquet_row_group(&mut writer, &chunk, key, zeroduck)?;
                chunk.clear();
            }
        }
        if !chunk.is_empty() {
            write_parquet_row_group(&mut writer, &chunk, key, zeroduck)?;
        }
        for add_chunk in additions.chunks(PARQUET_ROW_GROUP_ROWS) {
            write_parquet_row_group(&mut writer, add_chunk, key, zeroduck)?;
        }
        writer.close().map_err(pq_err)?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn read_parquet_string_columns(
    path: &Path,
    columns: &[&str],
) -> StoreResult<Option<Vec<Vec<String>>>> {
    let file = std::fs::File::open(path)?;
    let reader = SerializedFileReader::new(file).map_err(pq_err)?;
    read_parquet_string_columns_from(&reader, columns)
}

fn read_parquet_string_columns_from<R: ChunkReader + 'static>(
    reader: &SerializedFileReader<R>,
    columns: &[&str],
) -> StoreResult<Option<Vec<Vec<String>>>> {
    let schema = reader.metadata().file_metadata().schema_descr();
    let mut indices = Vec::with_capacity(columns.len());
    for want in columns {
        let idx = schema.columns().iter().position(|c| c.name() == *want);
        let Some(idx) = idx else {
            return Ok(None);
        };
        indices.push(idx);
    }
    let mut out: Vec<Vec<String>> = vec![Vec::new(); columns.len()];
    for rg_idx in 0..reader.metadata().num_row_groups() {
        let rg = reader.get_row_group(rg_idx).map_err(pq_err)?;
        for (slot, &col_idx) in indices.iter().enumerate() {
            let col_reader = rg.get_column_reader(col_idx).map_err(pq_err)?;
            let mut typed = get_typed_column_reader::<ByteArrayType>(col_reader);
            loop {
                let mut values: Vec<ByteArray> = Vec::new();
                let (records_read, values_read, _) = typed
                    .read_records(1024, None, None, &mut values)
                    .map_err(pq_err)?;
                if records_read == 0 && values_read == 0 {
                    break;
                }
                for v in values.iter().take(values_read) {
                    out[slot].push(String::from_utf8_lossy(v.data()).into_owned());
                }
                if records_read == 0 {
                    break;
                }
            }
        }
    }
    Ok(Some(out))
}

/// Stream a plain Parquet folder row by row to extract `(key, Message-ID)`,
/// decrypting only one raw message at a time. Avoids loading a multi-GB
/// folder into memory just to backfill a UID map.
fn read_parquet_message_ids_stream(
    path: &Path,
    store_key: &[u8; 32],
) -> StoreResult<Vec<(String, String)>> {
    let file = std::fs::File::open(path)?;
    let reader = SerializedFileReader::new(file).map_err(pq_err)?;
    let iter = reader.get_row_iter(None).map_err(pq_err)?;
    let mut out = Vec::new();
    for row in iter {
        let row = row.map_err(pq_err)?;
        let (mut key, mut raw) = (String::new(), Vec::new());
        for (name, field) in row.get_column_iter() {
            match (name.as_str(), field) {
                ("key", Field::Bytes(b)) => key = String::from_utf8_lossy(b.data()).into_owned(),
                ("key", Field::Str(s)) => key = s.clone(),
                ("raw", Field::Bytes(b)) => raw = decrypt_raw(store_key, b.data())?,
                _ => {}
            }
        }
        if !key.is_empty() {
            let head_end = rustbird_mime::header_block_end(&raw).min(raw.len());
            let mid = rustbird_mime::parse_message_meta(&raw[..head_end])
                .message_id
                .unwrap_or_default();
            out.push((key, mid));
        }
    }
    Ok(out)
}

/// Positional file reader for cached Parquet readers.  The parquet crate's
/// `File` implementation clones the OS handle, so concurrent reads share one
/// file cursor; `seek_read`/`read_at` keeps every reader independent.
#[derive(Clone)]
struct SafeFileReader {
    file: Arc<std::fs::File>,
    len: u64,
}

impl SafeFileReader {
    fn open(path: &Path) -> io::Result<Self> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file: Arc::new(file),
            len,
        })
    }
}

struct SafeFileCursor {
    file: Arc<std::fs::File>,
    pos: u64,
    len: u64,
}

impl Read for SafeFileCursor {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let want = buf.len().min((self.len - self.pos) as usize);
        let n = read_file_at(&self.file, &mut buf[..want], self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Length for SafeFileReader {
    fn len(&self) -> u64 {
        self.len
    }
}

impl ChunkReader for SafeFileReader {
    type T = SafeFileCursor;

    fn get_read(&self, start: u64) -> parquet::errors::Result<Self::T> {
        Ok(SafeFileCursor {
            file: Arc::clone(&self.file),
            pos: start,
            len: self.len,
        })
    }

    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<Bytes> {
        let mut buf = vec![0u8; length];
        let mut filled = 0usize;
        while filled < length {
            let n = read_file_at(
                &self.file,
                &mut buf[filled..],
                start + filled as u64,
            )
            .map_err(|e| ParquetError::External(Box::new(e)))?;
            if n == 0 {
                return Err(ParquetError::EOF(format!(
                    "Expected to read {} bytes at offset {}, read only {}",
                    length, start, filled
                )));
            }
            filled += n;
        }
        Ok(Bytes::from(buf))
    }
}

#[cfg(windows)]
fn read_file_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

#[cfg(not(windows))]
fn read_file_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

type CachedParquetReader = SerializedFileReader<SafeFileReader>;

const STREAMING_PARQUET_THRESHOLD: u64 = 64 * 1024 * 1024;

fn parquet_is_large(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.len() > STREAMING_PARQUET_THRESHOLD)
        .unwrap_or(false)
}

/// Read only requested INT64 columns (row group by row group).
fn read_parquet_i64_columns_from<R: ChunkReader + 'static>(
    reader: &SerializedFileReader<R>,
    columns: &[&str],
) -> StoreResult<Option<Vec<Vec<i64>>>> {
    let schema = reader.metadata().file_metadata().schema_descr();
    let mut indices = Vec::with_capacity(columns.len());
    for want in columns {
        let Some(idx) = schema.columns().iter().position(|c| c.name() == *want) else {
            return Ok(None);
        };
        indices.push(idx);
    }
    let mut out: Vec<Vec<i64>> = vec![Vec::new(); columns.len()];
    for rg_idx in 0..reader.metadata().num_row_groups() {
        let rg = reader.get_row_group(rg_idx).map_err(pq_err)?;
        for (slot, &col_idx) in indices.iter().enumerate() {
            let col_reader = rg.get_column_reader(col_idx).map_err(pq_err)?;
            let mut typed = get_typed_column_reader::<Int64Type>(col_reader);
            loop {
                let mut values: Vec<i64> = Vec::new();
                let (records_read, values_read, _) = typed
                    .read_records(1024, None, None, &mut values)
                    .map_err(pq_err)?;
                if records_read == 0 && values_read == 0 {
                    break;
                }
                out[slot].extend(values.into_iter().take(values_read));
                if records_read == 0 {
                    break;
                }
            }
        }
    }
    Ok(Some(out))
}

/// Build listing metadata from ZeroDuck header columns without loading raw
/// bodies. Used for multi-GB folders so the UI can open them safely.
fn read_parquet_meta_fast<R: ChunkReader + 'static>(
    reader: &SerializedFileReader<R>,
    folder: &str,
) -> StoreResult<Option<Vec<MessageMeta>>> {
    let Some(mut scols) = read_parquet_string_columns_from(
        reader,
        &[
            "key",
            "flags",
            "subject",
            "from_addr",
            "to_addr",
            "message_id",
        ],
    )?
    else {
        return Ok(None);
    };
    let Some(mut icols) = read_parquet_i64_columns_from(reader, &["date", "internal_date"])?
    else {
        return Ok(None);
    };
    let internal_dates = icols.pop().unwrap_or_default();
    let dates = icols.pop().unwrap_or_default();
    let mids = scols.pop().unwrap_or_default();
    let tos = scols.pop().unwrap_or_default();
    let froms = scols.pop().unwrap_or_default();
    let subjects = scols.pop().unwrap_or_default();
    let flags = scols.pop().unwrap_or_default();
    let keys = scols.pop().unwrap_or_default();
    let n = keys.len();
    let mut out = Vec::with_capacity(n);
    for (i, key) in keys.iter().enumerate() {
        // `internal_date` is the metadata copy of the RFC 5322 Date header;
        // the base `date` column is insertion time and must only be a fallback.
        let real_date = internal_dates
            .get(i)
            .copied()
            .filter(|v| *v > 0)
            .or_else(|| dates.get(i).copied().filter(|v| *v > 0));
        let mid = mids.get(i).map(|s| s.trim()).filter(|s| !s.is_empty());
        out.push(MessageMeta {
            id: key.clone(),
            folder: Arc::from(folder),
            flags: Flags::from_maildir(flags.get(i).map(String::as_str).unwrap_or("")),
            size: 0,
            internal_date: real_date,
            message_id: mid.map(str::to_string),
            from: froms.get(i).cloned().unwrap_or_default(),
            to: tos.get(i).cloned().unwrap_or_default(),
            subject: subjects.get(i).cloned().unwrap_or_default(),
            date: real_date,
            has_attachments: false,
            tags: Vec::new(),
            references: Vec::new(),
        });
    }
    Ok(Some(out))
}

fn parquet_column_index(
    schema: &parquet::schema::types::SchemaDescriptor,
    name: &str,
) -> Option<usize> {
    schema.columns().iter().position(|c| c.name() == name)
}

/// Decode one BYTE_ARRAY value from a row group, skipping earlier records
/// without decompressing their data pages.
fn read_parquet_byte_array_at(
    rg: &dyn RowGroupReader,
    col_idx: usize,
    row_in_group: usize,
) -> StoreResult<Option<Vec<u8>>> {
    let reader = rg.get_column_reader(col_idx).map_err(pq_err)?;
    match reader {
        ColumnReader::ByteArrayColumnReader(mut typed) => {
            let skipped = typed.skip_records(row_in_group).map_err(pq_err)?;
            if skipped < row_in_group {
                return Ok(None);
            }
            let mut values: Vec<ByteArray> = Vec::with_capacity(1);
            let (records, values_read, _) = typed
                .read_records(1, None, None, &mut values)
                .map_err(pq_err)?;
            if records == 0 || values_read == 0 || values.is_empty() {
                return Ok(None);
            }
            Ok(Some(values[0].data().to_vec()))
        }
        _ => Err(StoreError::Invalid("parquet column type mismatch".into())),
    }
}

fn read_parquet_i64_at(
    rg: &dyn RowGroupReader,
    col_idx: usize,
    row_in_group: usize,
) -> StoreResult<Option<i64>> {
    let reader = rg.get_column_reader(col_idx).map_err(pq_err)?;
    match reader {
        ColumnReader::Int64ColumnReader(mut typed) => {
            let skipped = typed.skip_records(row_in_group).map_err(pq_err)?;
            if skipped < row_in_group {
                return Ok(None);
            }
            let mut values: Vec<i64> = Vec::with_capacity(1);
            let (records, values_read, _) = typed
                .read_records(1, None, None, &mut values)
                .map_err(pq_err)?;
            if records == 0 || values_read == 0 || values.is_empty() {
                return Ok(None);
            }
            Ok(Some(values[0]))
        }
        _ => Err(StoreError::Invalid("parquet column type mismatch".into())),
    }
}

/// Build key -> (row group, row in group) without reading the raw column.
fn read_parquet_key_index<R: ChunkReader + 'static>(
    reader: &SerializedFileReader<R>,
) -> StoreResult<HashMap<String, (usize, usize)>> {
    let schema = reader.metadata().file_metadata().schema_descr();
    let key_idx = parquet_column_index(schema, "key")
        .ok_or_else(|| StoreError::Invalid("parquet key column missing".into()))?;
    let mut index = HashMap::new();
    for rg_idx in 0..reader.metadata().num_row_groups() {
        let rg = reader.get_row_group(rg_idx).map_err(pq_err)?;
        let col_reader = rg.get_column_reader(key_idx).map_err(pq_err)?;
        let mut typed = get_typed_column_reader::<ByteArrayType>(col_reader);
        let mut row_in_group = 0usize;
        loop {
            let mut values: Vec<ByteArray> = Vec::new();
            let (records_read, values_read, _) = typed
                .read_records(1024, None, None, &mut values)
                .map_err(pq_err)?;
            if records_read == 0 && values_read == 0 {
                break;
            }
            for value in values.iter().take(values_read) {
                let key = String::from_utf8_lossy(value.data()).into_owned();
                index.insert(key, (rg_idx, row_in_group));
                row_in_group += 1;
            }
            if records_read == 0 {
                break;
            }
        }
    }
    Ok(index)
}

/// Base flags column for a Parquet folder (key -> flags), no raw reads.
fn read_parquet_flags_map(path: &Path) -> StoreResult<HashMap<String, Flags>> {
    let Some(cols) = read_parquet_string_columns(path, &["key", "flags"])? else {
        return Err(StoreError::Invalid(
            "parquet key/flags columns missing".into(),
        ));
    };
    flags_map_from_columns(cols)
}

fn read_parquet_flags_map_from<R: ChunkReader + 'static>(
    reader: &SerializedFileReader<R>,
) -> StoreResult<HashMap<String, Flags>> {
    let Some(cols) = read_parquet_string_columns_from(reader, &["key", "flags"])? else {
        return Err(StoreError::Invalid(
            "parquet key/flags columns missing".into(),
        ));
    };
    flags_map_from_columns(cols)
}

fn flags_map_from_columns(mut cols: Vec<Vec<String>>) -> StoreResult<HashMap<String, Flags>> {
    let flags = cols.pop().unwrap_or_default();
    let keys = cols.pop().unwrap_or_default();
    let mut out = HashMap::with_capacity(keys.len());
    for (key, value) in keys.into_iter().zip(flags) {
        out.insert(key, Flags::from_maildir(&value));
    }
    Ok(out)
}

fn read_parquet(
    path: &Path,
    store_key: &[u8; 32],
    with_raw: bool,
) -> StoreResult<Vec<StoredMessage>> {
    let file = std::fs::File::open(path)?;
    let reader = SerializedFileReader::new(file).map_err(pq_err)?;
    let iter = reader.get_row_iter(None).map_err(pq_err)?;
    let mut out = Vec::new();
    for row in iter {
        let row = row.map_err(pq_err)?;
        let (mut key, mut flags_txt, mut date, mut raw) =
            (String::new(), String::new(), 0i64, Vec::new());
        for (name, field) in row.get_column_iter() {
            match (name.as_str(), field) {
                ("key", Field::Bytes(b)) => key = String::from_utf8_lossy(b.data()).into_owned(),
                ("key", Field::Str(s)) => key = s.clone(),
                ("flags", Field::Bytes(b)) => {
                    flags_txt = String::from_utf8_lossy(b.data()).into_owned()
                }
                ("flags", Field::Str(s)) => flags_txt = s.clone(),
                ("date", Field::Long(v)) => date = *v,
                ("raw", Field::Bytes(b)) if with_raw => {
                    raw = decrypt_raw(store_key, b.data())?;
                }
                _ => {}
            }
        }
        if !key.is_empty() {
            out.push(StoredMessage {
                key,
                flags: Flags::from_maildir(&flags_txt),
                date,
                raw,
            });
        }
    }
    Ok(out)
}

/// Cheap change detector for a folder Parquet file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FolderFingerprint {
    len: u64,
    secs: i64,
    nanos: u32,
}
fn hex_decode_bytes(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    for i in (0..text.len()).step_by(2) {
        let hi = (text.as_bytes()[i] as char).to_digit(16)?;
        let lo = (text.as_bytes()[i + 1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

fn folder_display_name(stem: &str) -> String {
    if stem.eq_ignore_ascii_case(FOLDER_INBOX) {
        FOLDER_INBOX.to_string()
    } else {
        stem.strip_prefix('.').unwrap_or(stem).replace('.', "/")
    }
}

fn sqlite_path_tmp(path: &Path) -> PathBuf {
    let base = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "folder.sqlite".into());
    path.with_file_name(format!(".{}.{}.tmp", base, unique_name()))
}

fn format_write_sqlite(
    path: &Path,
    rows: &[StoredMessage],
    key: Option<(&[u8; 32], EncryptionMode)>,
) -> StoreResult<()> {
    let tmp = sqlite_path_tmp(path);
    let _ = std::fs::remove_file(&tmp);
    let res: StoreResult<()> = (|| {
        let mut conn = rusqlite::Connection::open(&tmp)?;
        conn.execute_batch(
            "PRAGMA journal_mode=OFF;
             PRAGMA synchronous=OFF;
             CREATE TABLE messages(
               key TEXT PRIMARY KEY NOT NULL,
               flags TEXT NOT NULL,
               date INTEGER NOT NULL,
               raw BLOB NOT NULL
             );",
        )?;
        let tx = conn.transaction()?;
        {
            let mut stmt =
                tx.prepare("INSERT INTO messages(key, flags, date, raw) VALUES(?1, ?2, ?3, ?4)")?;
            for row in rows {
                let stored = match key {
                    Some((k, mode)) => encrypt_raw_mode(k, mode, &row.raw)?,
                    None => row.raw.clone(),
                };
                stmt.execute(rusqlite::params![
                    row.key,
                    row.flags.to_maildir(),
                    row.date,
                    stored
                ])?;
            }
        }
        tx.commit()?;
        let _ = conn.execute_batch("PRAGMA optimize;");
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn format_read_sqlite(
    path: &Path,
    store_key: &[u8; 32],
    with_raw: bool,
) -> StoreResult<Vec<StoredMessage>> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    let mut out = Vec::new();
    if with_raw {
        let mut stmt = conn.prepare("SELECT key, flags, date, raw FROM messages ORDER BY rowid")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })?;
        for row in rows {
            let (key, flags, date, stored) = row?;
            out.push(StoredMessage {
                key,
                flags: Flags::from_maildir(&flags),
                date,
                raw: decrypt_raw(store_key, &stored)?,
            });
        }
    } else {
        // Metadata-only scans must not pull every raw message body out of
        // SQLite; selecting just the small columns keeps folder_stats and
        // message listings fast and memory-bounded.
        let mut stmt = conn.prepare("SELECT key, flags, date FROM messages ORDER BY rowid")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (key, flags, date) = row?;
            out.push(StoredMessage {
                key,
                flags: Flags::from_maildir(&flags),
                date,
                raw: Vec::new(),
            });
        }
    }
    Ok(out)
}

fn format_read_sqlite_row(
    path: &Path,
    id: &str,
    store_key: &[u8; 32],
    with_raw: bool,
) -> StoreResult<Option<StoredMessage>> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    let mut stmt = if with_raw {
        conn.prepare("SELECT key, flags, date, raw FROM messages WHERE key=?1")?
    } else {
        conn.prepare("SELECT key, flags, date, NULL FROM messages WHERE key=?1")?
    };
    let row = stmt
        .query_row(rusqlite::params![id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<Vec<u8>>>(3)?,
            ))
        })
        .optional()?;
    let Some((key, flags, date, stored)) = row else {
        return Ok(None);
    };
    let raw = if with_raw {
        match stored {
            Some(bytes) => decrypt_raw(store_key, &bytes)?,
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    Ok(Some(StoredMessage {
        key,
        flags: Flags::from_maildir(&flags),
        date,
        raw,
    }))
}

fn format_sqlite_flags(path: &Path) -> StoreResult<Vec<(String, Flags)>> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    let mut stmt = conn.prepare("SELECT key, flags FROM messages ORDER BY rowid")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            Flags::from_maildir(&r.get::<_, String>(1)?),
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn format_sqlite_update_flags(path: &Path, updates: &[(String, Flags)]) -> StoreResult<usize> {
    if updates.is_empty() {
        return Ok(0);
    }
    let mut conn = rusqlite::Connection::open(path)?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    let tx = conn.transaction()?;
    let mut changed = 0usize;
    {
        let mut stmt = tx.prepare("UPDATE messages SET flags=?1 WHERE key=?2")?;
        for (id, flags) in updates {
            changed += stmt.execute(rusqlite::params![flags.to_maildir(), id])?;
        }
    }
    tx.commit()?;
    Ok(changed)
}
fn parse_folder_eml_name(name: &str) -> Option<(String, Flags, i64)> {
    let stem = name.strip_suffix(".eml")?;
    let mut parts = stem.rsplitn(3, '.');
    let date_part = parts.next().unwrap_or("0");
    let flags_part = parts.next().unwrap_or("");
    let key_hex = parts.next().unwrap_or("");
    let key_bytes = hex_decode_bytes(key_hex)?;
    let key = String::from_utf8_lossy(&key_bytes).into_owned();
    if key.is_empty() {
        return None;
    }
    let flags = Flags::from_maildir(if flags_part == "_" { "" } else { flags_part });
    let date = date_part.parse::<i64>().unwrap_or(0);
    Some((key, flags, date))
}

fn read_folder_entry(
    name: &str,
    path: &Path,
    store_key: &[u8; 32],
    with_raw: bool,
) -> Option<StoreResult<StoredMessage>> {
    let (key, flags, date) = parse_folder_eml_name(name)?;
    let raw = if with_raw {
        match std::fs::read(path) {
            Ok(bytes) => match decrypt_raw(store_key, &bytes) {
                Ok(raw) => raw,
                Err(e) => return Some(Err(e)),
            },
            Err(e) => return Some(Err(e.into())),
        }
    } else {
        Vec::new()
    };
    Some(Ok(StoredMessage {
        key,
        flags,
        date,
        raw,
    }))
}

/// Read one message by key from a one-file-per-message folder without
/// touching the other files. The key is hex-encoded as the filename prefix,
/// so a directory scan only stats names and opens the matching file.
fn format_read_folder_row(
    path: &Path,
    id: &str,
    store_key: &[u8; 32],
    with_raw: bool,
) -> StoreResult<Option<StoredMessage>> {
    if !path.is_dir() {
        return Err(StoreError::NotFound(format!("folder {}", path.display())));
    }
    let prefix = format!("{}.", hex_encode(id.as_bytes()));
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(&prefix) || !name.ends_with(".eml") {
            continue;
        }
        let Some((key, flags, date)) = parse_folder_eml_name(&name) else {
            continue;
        };
        if key != id {
            continue;
        }
        let raw = if with_raw {
            let bytes = std::fs::read(entry.path())?;
            decrypt_raw(store_key, &bytes)?
        } else {
            Vec::new()
        };
        return Ok(Some(StoredMessage {
            key,
            flags,
            date,
            raw,
        }));
    }
    Ok(None)
}

fn format_read_folder(
    path: &Path,
    store_key: &[u8; 32],
    with_raw: bool,
) -> StoreResult<Vec<StoredMessage>> {
    if !path.is_dir() {
        return Err(StoreError::NotFound(format!("folder {}", path.display())));
    }
    let mut entries: Vec<(String, PathBuf)> = std::fs::read_dir(path)?
        .filter_map(|e| e.ok())
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .filter(|(name, p)| p.is_file() && name.ends_with(".eml"))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    if !with_raw || entries.len() < 32 {
        let mut out = Vec::with_capacity(entries.len());
        for (name, p) in entries {
            if let Some(row) = read_folder_entry(&name, &p, store_key, with_raw) {
                out.push(row?);
            }
        }
        return Ok(out);
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 12)
        .min(entries.len());
    let chunk_size = entries.len().div_ceil(workers);
    let mut collected: Vec<(usize, StoreResult<StoredMessage>)> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for (ci, chunk) in entries.chunks(chunk_size).enumerate() {
            let base = ci * chunk_size;
            handles.push(scope.spawn(move || {
                let mut rows = Vec::new();
                for (j, (name, p)) in chunk.iter().enumerate() {
                    if let Some(row) = read_folder_entry(name, p, store_key, with_raw) {
                        rows.push((base + j, row));
                    }
                }
                rows
            }));
        }
        let mut all = Vec::new();
        for handle in handles {
            if let Ok(rows) = handle.join() {
                all.extend(rows);
            }
        }
        all
    });
    collected.sort_by_key(|(idx, _)| *idx);
    let mut out = Vec::with_capacity(entries.len());
    for (_, row) in collected {
        out.push(row?);
    }
    Ok(out)
}

fn format_write_folder(
    path: &Path,
    rows: &[StoredMessage],
    key: Option<(&[u8; 32], EncryptionMode)>,
) -> StoreResult<()> {
    let parent = path
        .parent()
        .ok_or_else(|| StoreError::Invalid("bad folder path".into()))?;
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "folder.maildir".into());
    let tmp = path.with_file_name(format!("{file_name}.tmp-{}", std::process::id()));
    let old = path.with_file_name(format!("{file_name}.old-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let _ = std::fs::remove_dir_all(&old);
    std::fs::create_dir_all(&tmp)?;
    let res: StoreResult<()> = (|| {
        for row in rows {
            let stored = match key {
                Some((k, mode)) => encrypt_raw_mode(k, mode, &row.raw)?,
                None => row.raw.clone(),
            };
            let flags = row.flags.to_maildir();
            let flags = if flags.is_empty() {
                "_"
            } else {
                flags.as_str()
            };
            let name = format!(
                "{}.{}.{}.eml",
                hex_encode(row.key.as_bytes()),
                flags,
                row.date
            );
            std::fs::write(tmp.join(name), stored)?;
        }
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    let had_old = path.exists();
    if had_old {
        std::fs::rename(path, &old)?;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        if had_old {
            let _ = std::fs::rename(&old, path);
        }
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e.into());
    }
    if had_old {
        let _ = std::fs::remove_dir_all(&old);
    }
    Ok(())
}

fn escape_mbox_from(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 16);
    let mut pos = 0usize;
    while pos < raw.len() {
        let line_start = pos;
        let nl = raw[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|r| pos + r + 1)
            .unwrap_or(raw.len());
        let line_end = nl.saturating_sub(1);
        let line = &raw[line_start..line_end];
        let mut i = 0usize;
        while i < line.len() && line[i] == b'>' {
            i += 1;
        }
        if line[i..].starts_with(b"From ") {
            out.push(b'>');
        }
        out.extend_from_slice(&raw[line_start..nl]);
        pos = nl;
    }
    out
}

fn unescape_mbox_from_owned(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut pos = 0usize;
    while pos < raw.len() {
        let line_end = raw[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|r| pos + r)
            .unwrap_or(raw.len());
        let line = &raw[pos..line_end];
        let mut i = 0usize;
        while i < line.len() && line[i] == b'>' {
            i += 1;
        }
        if i > 0 && line[i..].starts_with(b"From ") {
            out.extend_from_slice(&line[1..]);
        } else {
            out.extend_from_slice(line);
        }
        if line_end < raw.len() {
            out.push(b'\n');
            pos = line_end + 1;
        } else {
            pos = raw.len();
        }
    }
    out
}

/// Headers and payload bounds of one Rustbird mbox message block.
struct MboxBlockMeta {
    key: String,
    flags: Flags,
    date: i64,
    raw_len: Option<usize>,
    payload_start: Option<usize>,
}

fn parse_mbox_block_meta(block: &[u8]) -> Option<MboxBlockMeta> {
    let mut meta = MboxBlockMeta {
        key: String::new(),
        flags: Flags::default(),
        date: 0,
        raw_len: None,
        payload_start: None,
    };
    let mut pos = 0usize;
    while pos < block.len() {
        let nl = block[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|rel| pos + rel)
            .unwrap_or(block.len());
        let line = &block[pos..nl];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let text = String::from_utf8_lossy(line);
        if let Some(v) = text.strip_prefix("X-Rustbird-Key: ") {
            if let Some(bytes) = hex_decode_bytes(v.trim()) {
                meta.key = String::from_utf8_lossy(&bytes).into_owned();
            }
        } else if let Some(v) = text.strip_prefix("X-Rustbird-Flags: ") {
            meta.flags = Flags::from_maildir(v.trim());
        } else if let Some(v) = text.strip_prefix("X-Rustbird-Date: ") {
            meta.date = v.trim().parse::<i64>().unwrap_or(0);
        } else if let Some(v) = text.strip_prefix("X-Rustbird-Length: ") {
            meta.raw_len = v.trim().parse::<usize>().ok();
            let mut start = if nl < block.len() { nl + 1 } else { nl };
            // Older Rustbird mbox files had a blank line after the
            // metadata block.
            if start < block.len() && block[start] == b'\n' {
                start += 1;
            }
            meta.payload_start = Some(start);
            break;
        }
        if text.is_empty() {
            // Legacy format: blank line ends the metadata block.
            let split = if nl < block.len() { nl + 1 } else { nl };
            if meta.raw_len.is_some() {
                meta.payload_start = Some(split);
            }
            break;
        }
        if nl >= block.len() {
            break;
        }
        pos = nl + 1;
    }
    if meta.key.is_empty() {
        None
    } else {
        Some(meta)
    }
}

fn mbox_payload_bounds(block: &[u8], payload_start: Option<usize>) -> Option<(usize, usize)> {
    let start = match payload_start {
        Some(start) => start.min(block.len()),
        None => {
            let split = block.windows(2).position(|w| w == b"\n\n")?;
            split + 2
        }
    };
    let mut end = block.len();
    if end >= start + 2 && &block[end - 2..end] == b"\n\n" {
        end -= 2;
    }
    Some((start, end))
}

fn decode_mbox_payload(
    payload: &[u8],
    raw_len: Option<usize>,
    store_key: &[u8; 32],
) -> StoreResult<Vec<u8>> {
    let unescaped = unescape_mbox_from_owned(payload);
    let exact = match raw_len {
        Some(n) if n <= unescaped.len() => unescaped[..n].to_vec(),
        _ => unescaped,
    };
    decrypt_raw(store_key, &exact)
}

fn format_read_mbox(
    path: &Path,
    store_key: &[u8; 32],
    with_raw: bool,
) -> StoreResult<Vec<StoredMessage>> {
    let data = std::fs::read(path)?;
    let mut out = Vec::new();
    for r in split_mbox_ranges(&data) {
        let block = &data[r];
        let Some(meta) = parse_mbox_block_meta(block) else {
            continue;
        };
        let Some((start, end)) = mbox_payload_bounds(block, meta.payload_start) else {
            continue;
        };
        let raw = if with_raw {
            decode_mbox_payload(&block[start..end], meta.raw_len, store_key)?
        } else {
            Vec::new()
        };
        out.push(StoredMessage {
            key: meta.key,
            flags: meta.flags,
            date: meta.date,
            raw,
        });
    }
    Ok(out)
}

fn build_mbox_index(path: &Path) -> StoreResult<HashMap<String, MboxIndexEntry>> {
    let data = std::fs::read(path)?;
    let mut index = HashMap::new();
    for r in split_mbox_ranges(&data) {
        let block = &data[r.clone()];
        let Some(meta) = parse_mbox_block_meta(block) else {
            continue;
        };
        let Some((start, end)) = mbox_payload_bounds(block, meta.payload_start) else {
            continue;
        };
        index.insert(
            meta.key,
            MboxIndexEntry {
                payload_start: r.start + start,
                payload_end: r.start + end,
                raw_len: meta.raw_len,
                flags: meta.flags,
                date: meta.date,
            },
        );
    }
    Ok(index)
}

fn format_write_mbox(
    path: &Path,
    rows: &[StoredMessage],
    key: Option<(&[u8; 32], EncryptionMode)>,
) -> StoreResult<()> {
    let mut out: Vec<u8> = Vec::new();
    for row in rows {
        let stored = match key {
            Some((k, mode)) => encrypt_raw_mode(k, mode, &row.raw)?,
            None => row.raw.clone(),
        };
        out.extend_from_slice(b"From - ");
        out.extend_from_slice(format_mbox_date(row.date).as_bytes());
        out.extend_from_slice(b"\n");
        // Metadata headers sit in the message header block immediately before
        // the (possibly binary) stored payload. With plaintext storage the
        // resulting file is a standard Thunderbird-readable mbox; with
        // encryption enabled the payload is authenticated ciphertext.
        out.extend_from_slice(
            format!("X-Rustbird-Key: {}\n", hex_encode(row.key.as_bytes())).as_bytes(),
        );
        out.extend_from_slice(format!("X-Rustbird-Flags: {}\n", row.flags.to_maildir()).as_bytes());
        out.extend_from_slice(format!("X-Rustbird-Date: {}\n", row.date).as_bytes());
        out.extend_from_slice(format!("X-Rustbird-Length: {}\n", stored.len()).as_bytes());
        out.extend_from_slice(&escape_mbox_from(&stored));
        out.extend_from_slice(b"\n\n");
    }
    let base_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "folder.mbox".into());
    let tmp = path.with_file_name(format!(".{}.{}.tmp", base_name, unique_name()));
    let res: StoreResult<()> = (|| {
        std::fs::write(&tmp, &out)?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

// ------------------------------------------------------------------ CAS format
// Content-addressed, losslessly compressed folder file:
//   magic "RBCAS01\0"
//   u32 message_count, u32 blob_count
//   entries: key_len(u16) key flags(u32) date(i64) sha256(raw)(32)
//   blobs:   sha256(raw)(32) stored_len(u64) stored_bytes
// Blob bytes are zlib-compressed at best level, then optionally encrypted
// with the store key. Identical raw messages share one blob.

const CAS_MAGIC: &[u8; 8] = b"RBCAS01\0";

fn sha256_32(data: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

fn cas_pack_blob(raw: &[u8], key: Option<(&[u8; 32], EncryptionMode)>) -> StoreResult<Vec<u8>> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(raw)?;
    let compressed = encoder.finish()?;
    match key {
        Some((k, mode)) => encrypt_raw_mode(k, mode, &compressed),
        None => Ok(compressed),
    }
}

fn cas_unpack_blob(stored: &[u8], key: &[u8; 32]) -> StoreResult<Vec<u8>> {
    let compressed = decrypt_raw(key, stored)?;
    let mut decoder = flate2::read::ZlibDecoder::new(compressed.as_slice());
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|_| StoreError::Invalid("CAS compressed blob is damaged".into()))?;
    Ok(out)
}

fn format_write_cas(
    path: &Path,
    rows: &[StoredMessage],
    key: Option<(&[u8; 32], EncryptionMode)>,
) -> StoreResult<()> {
    let mut entries: Vec<u8> = Vec::new();
    let mut seen: HashSet<[u8; 32]> = HashSet::new();
    let mut blobs: Vec<([u8; 32], Vec<u8>)> = Vec::new();
    for row in rows {
        let hash = sha256_32(&row.raw);
        if seen.insert(hash) {
            let stored = cas_pack_blob(&row.raw, key)?;
            blobs.push((hash, stored));
        }
        let key_bytes = row.key.as_bytes();
        if key_bytes.len() > u16::MAX as usize {
            return Err(StoreError::Invalid("message key too long".into()));
        }
        entries.extend_from_slice(&(key_bytes.len() as u16).to_le_bytes());
        entries.extend_from_slice(key_bytes);
        entries.extend_from_slice(&row.flags.0.to_le_bytes());
        entries.extend_from_slice(&row.date.to_le_bytes());
        entries.extend_from_slice(&hash);
    }
    let base = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "folder.cas".into());
    let tmp = path.with_file_name(format!(".{}.{}.tmp", base, unique_name()));
    let res: StoreResult<()> = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(CAS_MAGIC)?;
        f.write_all(&(rows.len() as u32).to_le_bytes())?;
        f.write_all(&(blobs.len() as u32).to_le_bytes())?;
        f.write_all(&entries)?;
        for (hash, stored) in &blobs {
            f.write_all(hash)?;
            f.write_all(&(stored.len() as u64).to_le_bytes())?;
            f.write_all(stored)?;
        }
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn cas_read_exact(f: &mut std::fs::File, buf: &mut [u8]) -> StoreResult<()> {
    f.read_exact(buf)
        .map_err(|_| StoreError::Invalid("CAS folder is truncated".into()))
}

fn format_read_cas(
    path: &Path,
    store_key: &[u8; 32],
    with_raw: bool,
) -> StoreResult<Vec<StoredMessage>> {
    let mut f = std::fs::File::open(path)?;
    let mut magic = [0u8; 8];
    cas_read_exact(&mut f, &mut magic)?;
    if &magic != CAS_MAGIC {
        return Err(StoreError::Invalid("not a CAS folder".into()));
    }
    let mut b4 = [0u8; 4];
    cas_read_exact(&mut f, &mut b4)?;
    let count = u32::from_le_bytes(b4) as usize;
    cas_read_exact(&mut f, &mut b4)?;
    let blob_count = u32::from_le_bytes(b4) as usize;
    let mut entries: Vec<(String, Flags, i64, [u8; 32])> = Vec::with_capacity(count);
    let mut referenced: HashSet<[u8; 32]> = HashSet::new();
    for _ in 0..count {
        let mut b2 = [0u8; 2];
        cas_read_exact(&mut f, &mut b2)?;
        let key_len = u16::from_le_bytes(b2) as usize;
        let mut key_bytes = vec![0u8; key_len];
        cas_read_exact(&mut f, &mut key_bytes)?;
        cas_read_exact(&mut f, &mut b4)?;
        let flags = Flags(u32::from_le_bytes(b4));
        let mut b8 = [0u8; 8];
        cas_read_exact(&mut f, &mut b8)?;
        let date = i64::from_le_bytes(b8);
        let mut hash = [0u8; 32];
        cas_read_exact(&mut f, &mut hash)?;
        if with_raw {
            referenced.insert(hash);
        }
        entries.push((
            String::from_utf8_lossy(&key_bytes).into_owned(),
            flags,
            date,
            hash,
        ));
    }
    let mut raw_by_hash: HashMap<[u8; 32], Vec<u8>> = HashMap::new();
    for _ in 0..blob_count {
        let mut hash = [0u8; 32];
        cas_read_exact(&mut f, &mut hash)?;
        let mut b8 = [0u8; 8];
        cas_read_exact(&mut f, &mut b8)?;
        let len = u64::from_le_bytes(b8);
        if len > i64::MAX as u64 {
            return Err(StoreError::Invalid("CAS blob is too large".into()));
        }
        if with_raw && referenced.contains(&hash) {
            let file_len = f.metadata()?.len();
            let pos = f.stream_position()?;
            if len > file_len.saturating_sub(pos) {
                return Err(StoreError::Invalid("CAS folder is truncated".into()));
            }
            let mut stored = vec![0u8; len as usize];
            cas_read_exact(&mut f, &mut stored)?;
            let raw = cas_unpack_blob(&stored, store_key)?;
            raw_by_hash.insert(hash, raw);
        } else {
            f.seek(SeekFrom::Current(len as i64))?;
        }
    }
    let mut out = Vec::with_capacity(entries.len());
    for (key, flags, date, hash) in entries {
        let raw = if with_raw {
            raw_by_hash.get(&hash).cloned().unwrap_or_default()
        } else {
            Vec::new()
        };
        out.push(StoredMessage {
            key,
            flags,
            date,
            raw,
        });
    }
    Ok(out)
}

/// Read one message by key from a CAS folder: walk the compact entry table
/// to find its blob hash, then seek straight to that blob instead of
/// decrypting and inflating every blob in the folder.
fn format_read_cas_row(
    path: &Path,
    id: &str,
    store_key: &[u8; 32],
    with_raw: bool,
) -> StoreResult<Option<StoredMessage>> {
    let mut f = std::fs::File::open(path)?;
    let mut magic = [0u8; 8];
    cas_read_exact(&mut f, &mut magic)?;
    if &magic != CAS_MAGIC {
        return Err(StoreError::Invalid("not a CAS folder".into()));
    }
    let mut b4 = [0u8; 4];
    cas_read_exact(&mut f, &mut b4)?;
    let count = u32::from_le_bytes(b4) as usize;
    cas_read_exact(&mut f, &mut b4)?;
    let blob_count = u32::from_le_bytes(b4) as usize;
    let mut target: Option<(Flags, i64, [u8; 32])> = None;
    for _ in 0..count {
        let mut b2 = [0u8; 2];
        cas_read_exact(&mut f, &mut b2)?;
        let key_len = u16::from_le_bytes(b2) as usize;
        let mut key_bytes = vec![0u8; key_len];
        cas_read_exact(&mut f, &mut key_bytes)?;
        cas_read_exact(&mut f, &mut b4)?;
        let flags = Flags(u32::from_le_bytes(b4));
        let mut b8 = [0u8; 8];
        cas_read_exact(&mut f, &mut b8)?;
        let date = i64::from_le_bytes(b8);
        let mut hash = [0u8; 32];
        cas_read_exact(&mut f, &mut hash)?;
        if target.is_none() && key_bytes == id.as_bytes() {
            target = Some((flags, date, hash));
        }
    }
    let Some((flags, date, target_hash)) = target else {
        return Ok(None);
    };
    if !with_raw {
        return Ok(Some(StoredMessage {
            key: id.to_string(),
            flags,
            date,
            raw: Vec::new(),
        }));
    }
    let file_len = f.metadata()?.len();
    for _ in 0..blob_count {
        let mut hash = [0u8; 32];
        cas_read_exact(&mut f, &mut hash)?;
        let mut b8 = [0u8; 8];
        cas_read_exact(&mut f, &mut b8)?;
        let len = u64::from_le_bytes(b8);
        if len > i64::MAX as u64 {
            return Err(StoreError::Invalid("CAS blob is too large".into()));
        }
        let pos = f.stream_position()?;
        if len > file_len.saturating_sub(pos) {
            return Err(StoreError::Invalid("CAS folder is truncated".into()));
        }
        if hash == target_hash {
            let mut stored = vec![0u8; len as usize];
            cas_read_exact(&mut f, &mut stored)?;
            let raw = cas_unpack_blob(&stored, store_key)?;
            return Ok(Some(StoredMessage {
                key: id.to_string(),
                flags,
                date,
                raw,
            }));
        }
        f.seek(SeekFrom::Current(len as i64))?;
    }
    // Match the full reader's behaviour for a damaged table: keep metadata
    // and an empty body rather than failing the whole folder.
    Ok(Some(StoredMessage {
        key: id.to_string(),
        flags,
        date,
        raw: Vec::new(),
    }))
}

const THUNDERBIRD_STATE_FILE: &str = ".rustbird-thunderbird.json";

#[derive(Default, Clone, Debug, serde::Serialize, serde::Deserialize)]
struct ThunderbirdState {
    #[serde(default)]
    files: HashMap<String, ThunderbirdFileState>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct ThunderbirdFileState {
    #[serde(default)]
    offset: u64,
    #[serde(default)]
    folder: String,
}

/// Summary of one Thunderbird migration pass.
#[derive(Default, Clone, Debug)]
pub struct ThunderbirdMigration {
    pub profiles: usize,
    pub files: usize,
    pub messages: usize,
    pub folders: Vec<String>,
}

pub use rustbird_core::discover_thunderbird_profile_dirs;

fn is_thunderbird_mbox(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 5];
    use std::io::Read as _;
    f.read_exact(&mut head).is_ok() && &head == b"From "
}

fn collect_thunderbird_mboxes(
    dir: &Path,
    prefix: &[String],
    out: &mut Vec<(PathBuf, Vec<String>)>,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        let Some(name) = path.file_name().map(|s| s.to_string_lossy().into_owned()) else {
            continue;
        };
        if path.is_dir() {
            if let Some(stem) = name.strip_suffix(".sbd") {
                let mut next = prefix.to_vec();
                next.push(stem.to_string());
                collect_thunderbird_mboxes(&path, &next, out);
            }
            continue;
        }
        if name.starts_with('.') || !is_thunderbird_mbox(&path) {
            continue;
        }
        let mut segments = prefix.to_vec();
        segments.push(name);
        out.push((path, segments));
    }
}

/// Thunderbird disambiguates duplicate Local Folders entries per identity
/// with a `-<email>` suffix (for example `Sent-alice@example.com`).
/// Return the user-facing base name and whether such a suffix was present.
fn thunderbird_strip_email_suffix(name: &str) -> (&str, bool) {
    let Some(at) = name.rfind('@') else {
        return (name, false);
    };
    let Some(dash) = name[..at].rfind('-') else {
        return (name, false);
    };
    if dash == 0 || !name[at + 1..].contains('.') {
        return (name, false);
    }
    let base = &name[..dash];
    let suffix_ok = name[dash + 1..]
        .chars()
        .all(|c| !c.is_whitespace() && c != '/' && c != '\\');
    if suffix_ok {
        (base, true)
    } else {
        (name, false)
    }
}

/// Map a Thunderbird folder leaf to a canonical Rustbird special folder.
/// Handles `-<email>` identity suffixes and Thunderbird's numeric duplicate
/// suffix (`Sent-1`, `Drafts-2`) as well as localized special names.
fn thunderbird_special_folder(leaf: &str) -> Option<SpecialFolder> {
    let (base, _) = thunderbird_strip_email_suffix(leaf);
    if let Some(sp) = special_folder(base) {
        return Some(sp);
    }
    if let Some((stem, digits)) = base.rsplit_once('-') {
        if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
            return special_folder(stem);
        }
    }
    None
}

fn canonical_special(sp: SpecialFolder) -> &'static str {
    match sp {
        SpecialFolder::Inbox => FOLDER_INBOX,
        SpecialFolder::Sent => FOLDER_SENT,
        SpecialFolder::Drafts => FOLDER_DRAFTS,
        SpecialFolder::Trash => FOLDER_TRASH,
        SpecialFolder::Archive => FOLDER_ARCHIVE,
        SpecialFolder::Junk => FOLDER_JUNK,
        SpecialFolder::Outbox => FOLDER_OUTBOX,
    }
}

/// Read one string `user_pref("key", "value");` from Thunderbird `prefs.js`.
fn thunderbird_pref_string(text: &str, key: &str) -> Option<String> {
    let needle = format!("user_pref(\"{}\",", key);
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix(&needle) else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('"') else {
            continue;
        };
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    if let Some(n) = chars.next() {
                        out.push(n);
                    } else {
                        break;
                    }
                }
                '"' => return Some(out),
                _ => out.push(c),
            }
        }
    }
    None
}

/// Map each Thunderbird account email (lowercase) to the sanitized
/// ImapMail/Mail directory prefix it owns, from `prefs.js`.
fn thunderbird_email_prefixes(profile: &Path) -> HashMap<String, String> {
    let Ok(bytes) = std::fs::read(profile.join("prefs.js")) else {
        return HashMap::new();
    };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let mut servers: HashSet<String> = HashSet::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("user_pref(\"mail.server.") else {
            continue;
        };
        let Some((srv, _)) = rest.split_once('.') else {
            continue;
        };
        if !srv.is_empty() {
            servers.insert(srv.to_string());
        }
    }
    let mut out = HashMap::new();
    for srv in servers {
        let base = format!("mail.server.{}", srv);
        let typ = thunderbird_pref_string(&text, &format!("{}.type", base))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if typ == "none" {
            continue;
        }
        let Some(rel) = thunderbird_pref_string(&text, &format!("{}.directory-rel", base)) else {
            continue;
        };
        let Some(dir) = rel.rsplit(['/', '\\']).next().filter(|s| !s.is_empty()) else {
            continue;
        };
        let email = thunderbird_pref_string(&text, &format!("{}.userName", base))
            .or_else(|| thunderbird_pref_string(&text, &format!("{}.name", base)))
            .unwrap_or_default();
        if !email.contains('@') {
            continue;
        }
        out.insert(email.to_lowercase(), sanitize_folder_prefix(dir));
    }
    out
}

fn thunderbird_folder_name(
    account_name: &str,
    is_local: bool,
    segments: &[String],
    email_prefixes: &HashMap<String, String>,
) -> String {
    let clean = |s: &str| {
        let (base, _) = thunderbird_strip_email_suffix(s);
        let s = base.replace(['.', '/', '\\'], "_");
        let s = s.trim().to_string();
        if s.is_empty() {
            "_".to_string()
        } else {
            s
        }
    };
    let local_prefix = "local_folders";
    let prefix = if is_local {
        local_prefix.to_string()
    } else {
        sanitize_folder_prefix(account_name)
    };
    if let Some(leaf) = segments.last() {
        if let Some(sp) = thunderbird_special_folder(leaf) {
            let special = canonical_special(sp);
            if is_local {
                let (base, had_suffix) = thunderbird_strip_email_suffix(leaf);
                if had_suffix {
                    // `Sent-alice@example.com`: Thunderbird's per-identity
                    // copy of a special folder belongs to that account.
                    if let Some(email) = leaf.strip_prefix(base).and_then(|r| r.strip_prefix('-')) {
                        if let Some(account_prefix) = email_prefixes.get(&email.to_lowercase()) {
                            return format!("{}/{}", account_prefix, special);
                        }
                    }
                }
                return format!("{}/{}", local_prefix, special);
            }
            return format!("{}/{}", prefix, special);
        }
    }
    let joined = segments
        .iter()
        .map(|s| clean(s))
        .collect::<Vec<_>>()
        .join("/");
    format!("{}/{}", prefix, joined)
}

/// Result of [`Store::rotate_key`].
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyRotation {
    pub folders: usize,
    pub messages: usize,
    pub bytes: u64,
    pub duration_ms: u64,
    pub envelope_only: bool,
}

/// Result of converting every folder to a newly chosen storage format.
#[derive(Clone, Copy, Debug, Default)]
pub struct FormatConversion {
    pub folders: usize,
    pub messages: usize,
}

#[derive(Debug)]
struct CachedFolder {
    fingerprint: FolderFingerprint,
    /// Tag-sidecar stamp the metas' `tags` were filled from.
    tag_stamp: TagStamp,
    metas: Arc<Vec<MessageMeta>>,
}

struct CachedParquetIndex {
    fingerprint: FolderFingerprint,
    by_key: Arc<HashMap<String, (usize, usize)>>,
    reader: Arc<CachedParquetReader>,
}

impl std::fmt::Debug for CachedParquetIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedParquetIndex")
            .field("fingerprint", &self.fingerprint)
            .field("key_count", &self.by_key.len())
            .finish()
    }
}

#[derive(Debug, Clone)]
struct MboxIndexEntry {
    payload_start: usize,
    payload_end: usize,
    raw_len: Option<usize>,
    flags: Flags,
    date: i64,
}

#[derive(Debug, Clone)]
struct CachedMboxIndex {
    fingerprint: FolderFingerprint,
    by_key: Arc<HashMap<String, MboxIndexEntry>>,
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

type FlagOverlayMap = HashMap<String, HashMap<String, Flags>>;

#[derive(Debug, Default)]
struct FlagOverlayCache {
    stamp: TagStamp,
    loaded: bool,
    map: Arc<FlagOverlayMap>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DeltaMessage {
    key: String,
    flags: u32,
    date: i64,
    raw_hex: String,
}

/// Small encrypted sidecar for logical moves/expunges on immutable Parquet
/// archives: tombstones hide rows in the source folder and `added` carries
/// moved rows for the destination until the next full rewrite bakes them in.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct DeltaOverlayMap {
    #[serde(default)]
    removed: HashMap<String, Vec<String>>,
    #[serde(default)]
    added: HashMap<String, Vec<DeltaMessage>>,
}

impl DeltaOverlayMap {
    fn is_removed(&self, folder: &str, key: &str) -> bool {
        self.removed
            .get(folder)
            .is_some_and(|keys| keys.iter().any(|k| k == key))
    }

    fn added_message(&self, folder: &str, key: &str) -> Option<&DeltaMessage> {
        self.added
            .get(folder)?
            .iter()
            .find(|m| m.key == key)
    }

    fn added_rows(&self, folder: &str) -> Vec<StoredMessage> {
        self.added
            .get(folder)
            .map(|list| {
                list.iter()
                    .filter_map(|m| {
                        let raw = hex_decode_bytes(&m.raw_hex)?;
                        Some(StoredMessage {
                            key: m.key.clone(),
                            flags: Flags(m.flags),
                            date: m.date,
                            raw,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn remove_key(&mut self, folder: &str, key: &str) {
        if let Some(list) = self.added.get_mut(folder) {
            list.retain(|m| m.key != key);
            if list.is_empty() {
                self.added.remove(folder);
            }
        }
        if !self.is_removed(folder, key) {
            self.removed
                .entry(folder.to_string())
                .or_default()
                .push(key.to_string());
        }
    }

    fn add_row(&mut self, folder: &str, row: StoredMessage) {
        if let Some(list) = self.removed.get_mut(folder) {
            list.retain(|k| k != &row.key);
            if list.is_empty() {
                self.removed.remove(folder);
            }
        }
        let list = self.added.entry(folder.to_string()).or_default();
        let entry = DeltaMessage {
            key: row.key,
            flags: row.flags.0,
            date: row.date,
            raw_hex: hex_encode(&row.raw),
        };
        if let Some(slot) = list.iter_mut().find(|m| m.key == entry.key) {
            *slot = entry;
        } else {
            list.push(entry);
        }
    }

    fn set_added_flags(&mut self, folder: &str, key: &str, flags: Flags) -> bool {
        let Some(list) = self.added.get_mut(folder) else {
            return false;
        };
        let Some(item) = list.iter_mut().find(|m| m.key == key) else {
            return false;
        };
        item.flags = flags.0;
        true
    }

    fn clear_folder(&mut self, folder: &str) {
        self.removed.remove(folder);
        self.added.remove(folder);
    }

    fn is_empty(&self) -> bool {
        self.removed.values().all(|v| v.is_empty()) && self.added.values().all(|v| v.is_empty())
    }
}

#[derive(Debug, Default)]
struct DeltaOverlayCache {
    stamp: TagStamp,
    loaded: bool,
    map: Arc<DeltaOverlayMap>,
}

/// Cached decoded message for instant keyboard navigation. Bounded so a
/// long reading session cannot retain an entire mailbox in memory.
#[derive(Debug)]
struct CachedMessage {
    fingerprint: FolderFingerprint,
    tag_stamp: TagStamp,
    message: Arc<Message>,
}

#[derive(Debug, Default)]
struct MessageCache {
    entries: HashMap<(String, String), CachedMessage>,
    order: VecDeque<(String, String)>,
}

const MESSAGE_CACHE_CAP: usize = 64;

impl MessageCache {
    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    fn insert(&mut self, folder: &str, id: String, entry: CachedMessage) {
        let key = (folder.to_string(), id);
        if self.entries.insert(key.clone(), entry).is_none() {
            self.order.push_back(key);
        }
        while self.order.len() > MESSAGE_CACHE_CAP {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
            }
        }
    }

    fn get(
        &self,
        folder: &str,
        id: &str,
        fingerprint: &FolderFingerprint,
        tag_stamp: TagStamp,
    ) -> Option<Arc<Message>> {
        self.entries
            .get(&(folder.to_string(), id.to_string()))
            .filter(|c| &c.fingerprint == fingerprint && c.tag_stamp == tag_stamp)
            .map(|c| Arc::clone(&c.message))
    }
}

/// Lowercased decoded plain-text body per message for one folder. Kept only
/// in memory while the profile key is unlocked; never written to disk.
#[derive(Debug)]
struct TextIndexEntry {
    fingerprint: FolderFingerprint,
    entries: Arc<Vec<(String, String)>>,
    bytes: usize,
}

/// Bounded LRU of per-folder body-text indexes. Large mailboxes otherwise
/// accumulate every folder's decoded bodies in RAM as the user browses.
#[derive(Debug, Default)]
struct TextIndexCache {
    entries: HashMap<String, TextIndexEntry>,
    order: VecDeque<String>,
    bytes: usize,
}

const TEXT_INDEX_BUDGET_BYTES: usize = 64 * 1024 * 1024;

impl TextIndexCache {
    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }

    fn remove(&mut self, folder: &str) {
        if let Some(entry) = self.entries.remove(folder) {
            self.bytes = self.bytes.saturating_sub(entry.bytes);
            self.order.retain(|k| k != folder);
        }
    }

    fn insert(&mut self, folder: String, entry: TextIndexEntry) {
        self.remove(&folder);
        // A single oversized folder should not evict everything else and
        // then still blow the budget; skip caching it and let quick-filter
        // fall back to the exact store scan.
        if entry.bytes > TEXT_INDEX_BUDGET_BYTES {
            return;
        }
        self.bytes = self.bytes.saturating_add(entry.bytes);
        self.entries.insert(folder.clone(), entry);
        self.order.push_back(folder);
        while self.bytes > TEXT_INDEX_BUDGET_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
    cache: Arc<Mutex<HashMap<String, CachedFolder>>>,
    parquet_index: Arc<Mutex<HashMap<String, CachedParquetIndex>>>,
    mbox_index: Arc<Mutex<HashMap<String, CachedMboxIndex>>>,
    master_key: Arc<RwLock<[u8; 32]>>,
    key: Arc<RwLock<[u8; 32]>>,
    io_lock: Arc<RwLock<()>>,
    encrypt_mode: Arc<AtomicU8>,
    storage_format: Arc<AtomicU8>,
    tags: Arc<Mutex<TagCache>>,
    flag_overlay: Arc<Mutex<FlagOverlayCache>>,
    delta_overlay: Arc<Mutex<DeltaOverlayCache>>,
    message_cache: Arc<Mutex<MessageCache>>,
    text_index: Arc<Mutex<TextIndexCache>>,
}

/// File (under the store root) holding per-message tag keywords,
/// keyed by Maildir key. Keys survive moves between folders, so tags
/// follow a message without rewriting the file.
pub const MESSAGE_TAGS_FILE: &str = "message-tags.json";

/// Encrypted overlay of flag edits on Parquet and Mbox folders. Parquet
/// files are immutable row-oriented archives and Mbox is one sequential file
/// per folder; marking a message read/starred used to rewrite and re-encrypt
/// the whole folder. The overlay makes those common edits small atomic
/// writes; full folder rewrites and format conversions bake the current flags
/// into the archive and clear the folder's entry.
pub const MESSAGE_FLAGS_FILE: &str = "message-flags.json";

/// Encrypted sidecar with logical moves/expunges pending on immutable
/// Parquet folders; materialised by the next full folder rewrite.
pub const MESSAGE_DELTA_FILE: &str = "message-delta.json";

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        recover_interrupted_rotation(&root);
        let (master, key) = load_or_create_keys(&root);
        Store {
            root,
            cache: Arc::new(Mutex::new(HashMap::new())),
            parquet_index: Arc::new(Mutex::new(HashMap::new())),
            mbox_index: Arc::new(Mutex::new(HashMap::new())),
            master_key: Arc::new(RwLock::new(master)),
            key: Arc::new(RwLock::new(key)),
            io_lock: Arc::new(RwLock::new(())),
            encrypt_mode: Arc::new(AtomicU8::new(EncryptionMode::Aes256Gcm.code())),
            storage_format: Arc::new(AtomicU8::new(StorageFormat::ParquetZeroDuck.code())),
            tags: Arc::new(Mutex::new(TagCache::default())),
            flag_overlay: Arc::new(Mutex::new(FlagOverlayCache::default())),
            delta_overlay: Arc::new(Mutex::new(DeltaOverlayCache::default())),
            message_cache: Arc::new(Mutex::new(MessageCache::default())),
            text_index: Arc::new(Mutex::new(TextIndexCache::default())),
        }
    }

    fn current_key(&self) -> [u8; 32] {
        *self.key.read().unwrap_or_else(|p| p.into_inner())
    }

    pub fn set_storage_format(&self, format: StorageFormat) {
        self.storage_format.store(format.code(), Ordering::Relaxed);
        self.invalidate_all_cache();
    }

    pub fn storage_format(&self) -> StorageFormat {
        StorageFormat::from_code(self.storage_format.load(Ordering::Relaxed))
    }

    /// Convert every folder to `new_format` right now and remove all other
    /// format files, so the store keeps exactly one database format while the
    /// app is open. Writes use atomic temp+rename; old files are removed only
    /// after every folder converted, and a failure rolls back newly written
    /// target files.
    pub fn convert_storage_format(
        &self,
        new_format: StorageFormat,
    ) -> StoreResult<FormatConversion> {
        let _guard = self.io_lock.write().unwrap_or_else(|p| p.into_inner());
        let folders = self.list_folders_locked()?;
        let key = self.current_key();
        let mode = self.encryption_mode();
        let mut converted: Vec<(String, PathBuf, Vec<PathBuf>, Option<PathBuf>)> = Vec::new();
        let mut messages = 0usize;
        let result: StoreResult<()> = (|| {
            for folder in &folders {
                let (format, path) = match self.resolve_folder(folder) {
                    Ok(v) => v,
                    Err(StoreError::NotFound(_)) => continue,
                    Err(e) => return Err(e),
                };
                let target = self.folder_path_for(folder, new_format)?;
                let others: Vec<PathBuf> = self
                    .folder_paths(folder)?
                    .into_iter()
                    .map(|(_, p)| p)
                    .filter(|p| p != &target && p.exists())
                    .collect();
                if format == new_format && others.is_empty() {
                    // Already only in the target format.
                    continue;
                }
                let rows = self.read_rows_format_locked(folder, format, &path, true)?;
                messages += rows.len();
                let mut backup: Option<PathBuf> = None;
                if target.exists() {
                    let b = target.with_file_name(format!(
                        "{}.old-{}",
                        target
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "folder".into()),
                        unique_name()
                    ));
                    std::fs::rename(&target, &b)?;
                    backup = Some(b);
                }
                let wk = match mode {
                    EncryptionMode::None => None,
                    mode => Some((&key, mode)),
                };
                if let Err(e) = self.write_rows_format_at(new_format, &target, &rows, wk) {
                    if let Some(b) = backup {
                        if target.exists() {
                            Self::remove_folder_path(&target);
                        }
                        let _ = std::fs::rename(&b, &target);
                    }
                    return Err(e);
                }
                converted.push((folder.clone(), target, others, backup));
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                let converted_folders = converted.len();
                for (folder, target, others, backup) in converted {
                    for old in others {
                        if old != target {
                            Self::remove_folder_path(&old);
                        }
                    }
                    if let Some(b) = backup {
                        Self::remove_folder_path(&b);
                    }
                    let _ = self.clear_flag_overlay(&folder);
                    let _ = self.clear_delta_folder(&folder);
                }
                self.storage_format
                    .store(new_format.code(), Ordering::Relaxed);
                self.invalidate_all_cache();
                Ok(FormatConversion {
                    folders: converted_folders,
                    messages,
                })
            }
            Err(e) => {
                for (_folder, target, _, backup) in converted.into_iter().rev() {
                    if let Some(b) = backup {
                        Self::remove_folder_path(&target);
                        let _ = std::fs::rename(&b, &target);
                    } else if target.exists() {
                        Self::remove_folder_path(&target);
                    }
                }
                self.invalidate_all_cache();
                Err(e)
            }
        }
    }

    fn invalidate_all_cache(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
        if let Ok(mut index) = self.parquet_index.lock() {
            index.clear();
        }
        if let Ok(mut index) = self.mbox_index.lock() {
            index.clear();
        }
        if let Ok(mut cache) = self.message_cache.lock() {
            cache.clear();
        }
        if let Ok(mut index) = self.text_index.lock() {
            index.clear();
        }
    }

    /// Visit every row in `folder` without materialising the whole folder
    /// (Parquet/ParquetZeroDuck stream one row at a time; other formats fall
    /// back to their existing decoder). The callback returns `false` to stop
    /// early. Flag-overlay edits are applied to each row.
    pub(crate) fn for_each_row(
        &self,
        folder: &str,
        mut visit: impl FnMut(StoredMessage) -> StoreResult<bool>,
    ) -> StoreResult<()> {
        let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
        let (format, path) = self.resolve_folder(folder)?;
        if format == StorageFormat::Sqlite {
            let store_key = self.current_key();
            let conn = rusqlite::Connection::open_with_flags(
                &path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
            let mut stmt =
                conn.prepare("SELECT key, flags, date, raw FROM messages ORDER BY rowid")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            })?;
            for row in rows {
                let (key, flags, date, stored) = row?;
                let raw = decrypt_raw(&store_key, &stored)?;
                if !visit(StoredMessage {
                    key,
                    flags: Flags::from_maildir(&flags),
                    date,
                    raw,
                })? {
                    break;
                }
            }
            return Ok(());
        }
        if matches!(
            format,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) {
            let store_key = self.current_key();
            let (overlay, _) = self.flag_overlay_snapshot();
            let overrides = overlay.get(folder);
            let (delta, _) = self.delta_snapshot();
            let removed = delta.removed.get(folder);
            let mut stopped = false;
            let file = std::fs::File::open(&path)?;
            let reader = SerializedFileReader::new(file).map_err(pq_err)?;
            let iter = reader.get_row_iter(None).map_err(pq_err)?;
            for row in iter {
                let row = row.map_err(pq_err)?;
                let (mut key, mut flags_txt, mut date, mut raw) =
                    (String::new(), String::new(), 0i64, Vec::new());
                for (name, field) in row.get_column_iter() {
                    match (name.as_str(), field) {
                        ("key", Field::Bytes(b)) => {
                            key = String::from_utf8_lossy(b.data()).into_owned()
                        }
                        ("key", Field::Str(s)) => key = s.clone(),
                        ("flags", Field::Bytes(b)) => {
                            flags_txt = String::from_utf8_lossy(b.data()).into_owned()
                        }
                        ("flags", Field::Str(s)) => flags_txt = s.clone(),
                        ("date", Field::Long(v)) => date = *v,
                        ("raw", Field::Bytes(b)) => raw = decrypt_raw(&store_key, b.data())?,
                        _ => {}
                    }
                }
                if key.is_empty() {
                    continue;
                }
                if removed.is_some_and(|keys| keys.iter().any(|k| k == &key)) {
                    continue;
                }
                let mut flags = Flags::from_maildir(&flags_txt);
                if let Some(ov) = overrides.and_then(|m| m.get(&key)) {
                    flags = *ov;
                }
                if !visit(StoredMessage {
                    key,
                    flags,
                    date,
                    raw,
                })? {
                    stopped = true;
                    break;
                }
            }
            if !stopped {
                for row in delta.added_rows(folder) {
                    if !visit(row)? {
                        break;
                    }
                }
            }
            return Ok(());
        }
        let rows = self.read_rows_format_locked(folder, format, &path, true)?;
        for row in rows {
            if !visit(row)? {
                break;
            }
        }
        Ok(())
    }

    /// Clear derived caches that depend on a folder's archive. Flag-overlay
    /// edits do not call this for the Parquet meta cache (they update it in
    /// place), but full file replacements do.
    fn clear_folder_caches(&self, folder: &str) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.remove(folder);
        }
        if let Ok(mut index) = self.parquet_index.lock() {
            index.remove(folder);
        }
        if let Ok(mut index) = self.mbox_index.lock() {
            index.remove(folder);
        }
        if let Ok(mut cache) = self.message_cache.lock() {
            cache.entries.retain(|(f, _), _| f != folder);
            cache.order.retain(|(f, _)| f != folder);
        }
        if let Ok(mut index) = self.text_index.lock() {
            index.remove(folder);
        }
    }

    pub fn set_encryption(&self, on: bool) {
        self.set_encryption_mode(if on {
            EncryptionMode::Aes256Gcm
        } else {
            EncryptionMode::None
        });
    }

    pub fn set_encryption_mode(&self, mode: EncryptionMode) {
        self.encrypt_mode.store(mode.code(), Ordering::Relaxed);
    }

    pub fn encryption_mode(&self) -> EncryptionMode {
        EncryptionMode::from_code(self.encrypt_mode.load(Ordering::Relaxed))
    }

    pub fn encryption_enabled(&self) -> bool {
        self.encryption_mode() != EncryptionMode::None
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn key_path(&self) -> PathBuf {
        self.root.join(STORE_KEY_FILE)
    }

    /// Export the recoverable key material (master key + wrapped data key).
    /// Losing both this file and `Mail/.rustbird-key` makes encrypted mail
    /// and profile data unrecoverable.
    pub fn export_recovery_key(&self) -> String {
        let master = *self.master_key.read().unwrap_or_else(|p| p.into_inner());
        let dek = self.current_key();
        secure::encode_key_file(&master, &dek)
    }

    /// Details of the last key rotation, if any.
    pub fn last_rotation(&self) -> Option<RotationMeta> {
        let bytes = std::fs::read(self.root.join(ROTATION_META_FILE)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn write_rotation_meta(&self, meta: &RotationMeta) -> StoreResult<()> {
        std::fs::create_dir_all(&self.root)?;
        write_atomic(
            &self.root.join(ROTATION_META_FILE),
            &serde_json::to_vec_pretty(meta).unwrap_or_default(),
        )?;
        Ok(())
    }

    /// Count folders, messages and raw message bytes to show before a
    /// rewrite. Reads and decrypts the folders; call off the UI thread.
    pub fn encryption_scope(&self) -> StoreResult<EncryptionScope> {
        let folders = self.list_folders()?;
        let mut scope = EncryptionScope {
            folders: folders.len(),
            ..Default::default()
        };
        for folder in &folders {
            let (format, path) = match self.resolve_folder(folder) {
                Ok(v) => v,
                Err(StoreError::NotFound(_)) => continue,
                Err(e) => return Err(e),
            };
            let rows = self.read_rows_format(folder, format, &path, true)?;
            scope.messages += rows.len();
            scope.bytes += rows.iter().map(|r| r.raw.len() as u64).sum::<u64>();
        }
        Ok(scope)
    }

    fn folder_stem(clean: &str) -> String {
        if clean.eq_ignore_ascii_case(FOLDER_INBOX) {
            FOLDER_INBOX.to_string()
        } else {
            format!(".{}", clean.replace('/', "."))
        }
    }

    fn folder_path_for(&self, name: &str, format: StorageFormat) -> StoreResult<PathBuf> {
        let clean = sanitize_folder_name(name)?;
        let stem = Self::folder_stem(&clean);
        let file = match format {
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck => format!("{stem}.parquet"),
            StorageFormat::Folder => format!("{stem}.maildir"),
            StorageFormat::Mbox => format!("{stem}.mbox"),
            StorageFormat::Sqlite => format!("{stem}.sqlite"),
            StorageFormat::Cas => format!("{stem}.cas"),
        };
        Ok(self.root.join(file))
    }

    fn folder_paths(&self, name: &str) -> StoreResult<[(StorageFormat, PathBuf); 6]> {
        Ok([
            (
                StorageFormat::Parquet,
                self.folder_path_for(name, StorageFormat::Parquet)?,
            ),
            (
                StorageFormat::Folder,
                self.folder_path_for(name, StorageFormat::Folder)?,
            ),
            (
                StorageFormat::Mbox,
                self.folder_path_for(name, StorageFormat::Mbox)?,
            ),
            (
                StorageFormat::Sqlite,
                self.folder_path_for(name, StorageFormat::Sqlite)?,
            ),
            (
                StorageFormat::ParquetZeroDuck,
                self.folder_path_for(name, StorageFormat::ParquetZeroDuck)?,
            ),
            (
                StorageFormat::Cas,
                self.folder_path_for(name, StorageFormat::Cas)?,
            ),
        ])
    }

    fn resolve_folder(&self, folder: &str) -> StoreResult<(StorageFormat, PathBuf)> {
        let paths = self.folder_paths(folder)?;
        let want = self.storage_format();
        if let Some((_, p)) = paths.iter().find(|(f, p)| *f == want && p.exists()) {
            return Ok((want, p.clone()));
        }
        for (f, p) in paths {
            if p.exists() {
                return Ok((f, p));
            }
        }
        Err(StoreError::NotFound(format!("folder {}", folder)))
    }

    fn fingerprint_path(path: &Path, format: StorageFormat) -> Option<FolderFingerprint> {
        if format != StorageFormat::Folder {
            return Self::fingerprint(path);
        }
        if !path.is_dir() {
            return None;
        }
        // Folder-format writes replace the whole directory atomically, so
        // the directory mtime plus the sorted entry-name hash detect every
        // store-visible change without stat'ing thousands of .eml files.
        let md = std::fs::metadata(path).ok()?;
        let (mut secs, mut nanos) = (0i64, 0u32);
        if let Ok(t) = md.modified() {
            if let Ok(d) = t.duration_since(std::time::UNIX_EPOCH) {
                secs = d.as_secs() as i64;
                nanos = d.subsec_nanos();
            }
        }
        let mut names: Vec<String> = std::fs::read_dir(path)
            .ok()?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".eml"))
            .collect();
        names.sort_unstable();
        let mut hash: u64 = 0xcbf29ce484222325;
        for name in &names {
            for &b in name.as_bytes() {
                hash ^= b as u64;
                hash = hash.wrapping_mul(0x100000001b3);
            }
            hash ^= 0x1f;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= names.len() as u64;
        Some(FolderFingerprint {
            len: hash,
            secs,
            nanos,
        })
    }

    fn fingerprint(path: &Path) -> Option<FolderFingerprint> {
        let md = std::fs::metadata(path).ok()?;
        let (mut secs, mut nanos) = (0i64, 0u32);
        if let Ok(t) = md.modified() {
            if let Ok(d) = t.duration_since(std::time::UNIX_EPOCH) {
                secs = d.as_secs() as i64;
                nanos = d.subsec_nanos();
            }
        }
        Some(FolderFingerprint {
            len: md.len(),
            secs,
            nanos,
        })
    }

    fn read_rows_format_locked(
        &self,
        folder: &str,
        format: StorageFormat,
        path: &Path,
        with_raw: bool,
    ) -> StoreResult<Vec<StoredMessage>> {
        let key = self.current_key();
        let mut rows = match format {
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck => {
                read_parquet(path, &key, with_raw)
            }
            StorageFormat::Folder => format_read_folder(path, &key, with_raw),
            StorageFormat::Mbox => format_read_mbox(path, &key, with_raw),
            StorageFormat::Sqlite => format_read_sqlite(path, &key, with_raw),
            StorageFormat::Cas => format_read_cas(path, &key, with_raw),
        }?;
        self.apply_flag_overlay_rows(folder, &mut rows);
        self.apply_delta_rows(folder, &mut rows);
        Ok(rows)
    }

    fn read_rows_format(
        &self,
        folder: &str,
        format: StorageFormat,
        path: &Path,
        with_raw: bool,
    ) -> StoreResult<Vec<StoredMessage>> {
        let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
        self.read_rows_format_locked(folder, format, path, with_raw)
    }

    pub(crate) fn read_rows(&self, folder: &str) -> StoreResult<Vec<StoredMessage>> {
        let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
        let (format, path) = self.resolve_folder(folder)?;
        self.read_rows_format_locked(folder, format, &path, true)
    }

    /// Cheap folder fingerprint (file length + mtime, or content hash for
    /// folder-format mail folders) used by the Gloda index to skip
    /// re-reading an unchanged folder.
    pub(crate) fn gloda_fingerprint(&self, folder: &str) -> Option<(i64, i64, i64)> {
        let (format, path) = self.resolve_folder(folder).ok()?;
        let fp = Self::fingerprint_path(&path, format)?;
        Some((fp.len as i64, fp.secs, fp.nanos as i64))
    }

    fn remove_folder_path(path: &Path) {
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(path);
        } else if path.exists() {
            let _ = std::fs::remove_file(path);
        }
    }

    fn remove_folder_all_formats(&self, folder: &str) -> StoreResult<bool> {
        let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
        let paths = self.folder_paths(folder)?;
        let mut removed = false;
        for (_, path) in paths {
            if path.exists() {
                Self::remove_folder_path(&path);
                removed = true;
            }
        }
        if removed {
            self.invalidate_cache(folder);
        }
        Ok(removed)
    }

    fn write_rows_format_at(
        &self,
        format: StorageFormat,
        path: &Path,
        rows: &[StoredMessage],
        key: Option<(&[u8; 32], EncryptionMode)>,
    ) -> StoreResult<()> {
        match format {
            StorageFormat::Parquet => write_parquet(path, rows, key, false),
            StorageFormat::ParquetZeroDuck => write_parquet(path, rows, key, true),
            StorageFormat::Folder => format_write_folder(path, rows, key),
            StorageFormat::Mbox => format_write_mbox(path, rows, key),
            StorageFormat::Sqlite => format_write_sqlite(path, rows, key),
            StorageFormat::Cas => format_write_cas(path, rows, key),
        }
    }

    fn write_rows_locked(&self, folder: &str, rows: &[StoredMessage]) -> StoreResult<()> {
        if !self.root.is_dir() {
            std::fs::create_dir_all(&self.root)?;
        }
        let format = self.storage_format();
        let path = self.folder_path_for(folder, format)?;
        let key = self.current_key();
        let wk = match self.encryption_mode() {
            EncryptionMode::None => None,
            mode => Some((&key, mode)),
        };
        self.write_rows_format_at(format, &path, rows, wk)?;
        for (other, other_path) in self.folder_paths(folder)? {
            if other != format && other_path != path && other_path.exists() {
                Self::remove_folder_path(&other_path);
            }
        }
        self.clear_folder_caches(folder);
        // The rewritten file above baked the current flags and delta rows;
        // drop old sidecars so they cannot shadow the new archive.
        let _ = self.clear_flag_overlay(folder);
        let _ = self.clear_delta_folder(folder);
        gloda::invalidate_folder_state(&gloda::gloda_db_path(&self.root), folder);
        Ok(())
    }

    fn write_rows(&self, folder: &str, rows: &[StoredMessage]) -> StoreResult<()> {
        let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
        self.write_rows_locked(folder, rows)
    }

    /// Roll the profile key using envelope encryption: a fresh master key
    /// wraps the existing data-encryption key (DEK), so no message bodies
    /// are rewritten and rotation is effectively instant.
    pub fn rotate_key(&self) -> StoreResult<KeyRotation> {
        self.rotate_key_with_progress(false, None)
    }

    /// Full re-encryption/repair path: generate a fresh master and DEK and
    /// rewrite every folder under the current storage format/encryption
    /// mode. Crash-safe via a marker and per-folder backup files.
    pub fn rotate_key_rewrite(&self) -> StoreResult<KeyRotation> {
        self.rotate_key_with_progress(true, None)
    }

    /// Envelope rotation (`rewrite = false`) or full rewrite (`true`) with
    /// live progress updates. Envelope rotation atomically swaps the key
    /// file; full rewrite keeps backups until the new key file is installed
    /// and [`recover_interrupted_rotation`] finishes/rolls back a crash.
    pub fn rotate_key_with_progress(
        &self,
        rewrite: bool,
        progress: Option<Arc<KeyRotationProgress>>,
    ) -> StoreResult<KeyRotation> {
        let start = std::time::Instant::now();
        let folders = self.list_folders()?;
        let _guard = self.io_lock.write().unwrap_or_else(|p| p.into_inner());
        let mode = self.encryption_mode();
        let new_master = generate_store_key()?;
        let old_dek = self.current_key();
        let prog = progress.unwrap_or_else(|| Arc::new(KeyRotationProgress::default()));
        if !rewrite {
            if prog.snapshot().total_folders == 0 {
                let fresh = KeyRotationProgress::new(false, folders.len(), 0, 0);
                *prog.inner.lock().unwrap_or_else(|p| p.into_inner()) = fresh
                    .inner
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
            }
            write_store_key_file(&self.root, &new_master, &old_dek)?;
            {
                let mut master = self.master_key.write().unwrap_or_else(|p| p.into_inner());
                *master = new_master;
            }
            let duration_ms = start.elapsed().as_millis() as u64;
            let meta = RotationMeta {
                last_rotated: rustbird_mime::now_unix(),
                mode: encryption_mode_label(mode).to_string(),
                kind: "envelope".to_string(),
                folders: folders.len(),
                messages: 0,
                bytes: 0,
                duration_ms,
            };
            let _ = self.write_rotation_meta(&meta);
            {
                let mut g = prog.inner.lock().unwrap_or_else(|p| p.into_inner());
                g.total_folders = folders.len();
                g.done_folders = folders.len();
                g.stage = "Done".to_string();
                g.finished = true;
            }
            return Ok(KeyRotation {
                folders: folders.len(),
                messages: 0,
                bytes: 0,
                duration_ms,
                envelope_only: true,
            });
        }

        let new_dek = generate_store_key()?;
        let marker = self.root.join(ROTATION_MARKER_FILE);
        std::fs::create_dir_all(&self.root)?;
        write_atomic(
            &marker,
            secure::encode_key_file(&new_master, &new_dek).as_bytes(),
        )?;
        {
            let mut g = prog.inner.lock().unwrap_or_else(|p| p.into_inner());
            g.rewrite = true;
            g.total_folders = folders.len();
            g.stage = "Re-encrypting folders".to_string();
            if g.started.is_none() {
                g.started = Some(std::time::Instant::now());
            }
        }
        let mut backups: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut messages = 0usize;
        let mut bytes = 0u64;
        let mut rotated_folders = 0usize;
        let result: StoreResult<()> = (|| {
            for folder in &folders {
                {
                    let mut g = prog.inner.lock().unwrap_or_else(|p| p.into_inner());
                    g.current_folder = folder.clone();
                }
                let (format, path) = match self.resolve_folder(folder) {
                    Ok(v) => v,
                    Err(StoreError::NotFound(_)) => continue,
                    Err(e) => return Err(e),
                };
                let rows = self.read_rows_format_locked(folder, format, &path, true)?;
                let folder_bytes: u64 = rows.iter().map(|r| r.raw.len() as u64).sum();
                messages += rows.len();
                bytes += folder_bytes;
                let base = path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "folder".into());
                let backup = path.with_file_name(format!(
                    "{}{}{}",
                    base,
                    ROTATION_BACKUP_TAG,
                    unique_name()
                ));
                remove_disk_path(&backup);
                std::fs::rename(&path, &backup)?;
                backups.push((path.clone(), backup.clone()));
                let wk = match mode {
                    EncryptionMode::None => None,
                    mode => Some((&new_dek, mode)),
                };
                self.write_rows_format_at(format, &path, &rows, wk)?;
                rotated_folders += 1;
                {
                    let mut g = prog.inner.lock().unwrap_or_else(|p| p.into_inner());
                    g.done_folders = rotated_folders;
                    g.total_messages += rows.len();
                    g.done_messages = messages;
                    g.total_bytes += folder_bytes;
                    g.done_bytes = bytes;
                }
            }
            {
                let mut g = prog.inner.lock().unwrap_or_else(|p| p.into_inner());
                g.stage = "Swapping key file".to_string();
            }
            write_store_key_file(&self.root, &new_master, &new_dek)?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                {
                    let mut master = self.master_key.write().unwrap_or_else(|p| p.into_inner());
                    *master = new_master;
                }
                {
                    let mut key = self.key.write().unwrap_or_else(|p| p.into_inner());
                    *key = new_dek;
                }
                self.invalidate_all_cache();
                // Every folder was rewritten with the current flag and delta
                // overlays baked in under the new DEK; old-key sidecars are obsolete.
                self.clear_all_flag_overlays();
                self.clear_all_delta();
                for (_, backup) in &backups {
                    remove_disk_path(backup);
                }
                // The Gloda index contains derived message text; drop it so
                // it is rebuilt from the re-encrypted store on next search.
                let db = gloda::gloda_db_path(&self.root);
                for p in [
                    db.clone(),
                    db.with_extension("sqlite3-wal"),
                    db.with_extension("sqlite3-shm"),
                ] {
                    let _ = std::fs::remove_file(p);
                }
                let _ = std::fs::remove_file(&marker);
                let duration_ms = start.elapsed().as_millis() as u64;
                let meta = RotationMeta {
                    last_rotated: rustbird_mime::now_unix(),
                    mode: encryption_mode_label(mode).to_string(),
                    kind: "rewrite".to_string(),
                    folders: rotated_folders,
                    messages,
                    bytes,
                    duration_ms,
                };
                let _ = self.write_rotation_meta(&meta);
                {
                    let mut g = prog.inner.lock().unwrap_or_else(|p| p.into_inner());
                    g.stage = "Done".to_string();
                    g.finished = true;
                }
                Ok(KeyRotation {
                    folders: rotated_folders,
                    messages,
                    bytes,
                    duration_ms,
                    envelope_only: false,
                })
            }
            Err(e) => {
                for (original, backup) in backups.into_iter().rev() {
                    if backup.exists() {
                        remove_disk_path(&original);
                        let _ = std::fs::rename(&backup, &original);
                    }
                }
                self.invalidate_all_cache();
                let _ = std::fs::remove_file(&marker);
                {
                    let mut g = prog.inner.lock().unwrap_or_else(|p| p.into_inner());
                    g.error = Some(e.to_string());
                    g.finished = true;
                }
                Err(e)
            }
        }
    }
    /// Reconcile the persistent Gloda full-text/metadata index with every
    /// folder in the store. Long-running; callers run this off the UI
    /// thread. Searches use the index incrementally as folders become fresh.
    pub fn reconcile_gloda(&self) -> StoreResult<()> {
        let mut g = gloda::Gloda::open(&gloda::gloda_db_path(&self.root))?;
        g.reconcile(self, None)
    }

    fn invalidate_cache(&self, folder: &str) {
        self.clear_folder_caches(folder);
    }

    fn parquet_index_for(
        &self,
        folder: &str,
        path: &Path,
        fp: &FolderFingerprint,
    ) -> StoreResult<(
        Arc<HashMap<String, (usize, usize)>>,
        Arc<CachedParquetReader>,
    )> {
        {
            let index = self.parquet_index.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cached) = index.get(folder) {
                if &cached.fingerprint == fp {
                    return Ok((Arc::clone(&cached.by_key), Arc::clone(&cached.reader)));
                }
            }
        }
        let file = SafeFileReader::open(path)?;
        let reader = Arc::new(SerializedFileReader::new(file).map_err(pq_err)?);
        let built = Arc::new(read_parquet_key_index(&reader)?);
        let mut index = self.parquet_index.lock().unwrap_or_else(|p| p.into_inner());
        if index.len() >= PARQUET_READER_CACHE_CAP {
            if let Some(evict) = index
                .keys()
                .find(|existing| existing.as_str() != folder)
                .cloned()
            {
                index.remove(&evict);
            }
        }
        index.insert(
            folder.to_string(),
            CachedParquetIndex {
                fingerprint: fp.clone(),
                by_key: Arc::clone(&built),
                reader: Arc::clone(&reader),
            },
        );
        Ok((built, reader))
    }

    /// Read one Parquet row by key without materialising or decrypting any
    /// other message. Falls back to `None` when the key is not in the index.
    fn read_parquet_row_by_id(
        &self,
        folder: &str,
        path: &Path,
        id: &str,
        with_raw: bool,
    ) -> StoreResult<Option<StoredMessage>> {
        // Keep the read lock for the whole read so a concurrent archive
        // rewrite cannot swap the file under a cached reader.  The next read
        // sees the new fingerprint and reopens the cached reader.
        let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
        let fp = Self::fingerprint(path)
            .ok_or_else(|| StoreError::NotFound(format!("folder {}", folder)))?;
        let (index, reader) = self.parquet_index_for(folder, path, &fp)?;
        let Some(&(rg_idx, row_idx)) = index.get(id) else {
            return Ok(None);
        };
        let schema = reader.metadata().file_metadata().schema_descr();
        let flags_idx = parquet_column_index(schema, "flags")
            .ok_or_else(|| StoreError::Invalid("parquet flags column missing".into()))?;
        let date_idx = parquet_column_index(schema, "date")
            .ok_or_else(|| StoreError::Invalid("parquet date column missing".into()))?;
        let rg = reader.get_row_group(rg_idx).map_err(pq_err)?;
        let flags_bytes = read_parquet_byte_array_at(rg.as_ref(), flags_idx, row_idx)?
            .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))?;
        let date = read_parquet_i64_at(rg.as_ref(), date_idx, row_idx)?.unwrap_or(0);
        let raw = if with_raw {
            let raw_idx = parquet_column_index(schema, "raw")
                .ok_or_else(|| StoreError::Invalid("parquet raw column missing".into()))?;
            let enc = read_parquet_byte_array_at(rg.as_ref(), raw_idx, row_idx)?
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))?;
            decrypt_raw(&self.current_key(), &enc)?
        } else {
            Vec::new()
        };
        let mut flags = Flags::from_maildir(&String::from_utf8_lossy(&flags_bytes));
        if let Some(over) = self
            .flag_overlay_snapshot()
            .0
            .get(folder)
            .and_then(|m| m.get(id))
            .copied()
        {
            flags = over;
        }
        Ok(Some(StoredMessage {
            key: id.to_string(),
            flags,
            date,
            raw,
        }))
    }

    fn mbox_index_for(
        &self,
        folder: &str,
        path: &Path,
        fp: &FolderFingerprint,
    ) -> StoreResult<Arc<HashMap<String, MboxIndexEntry>>> {
        {
            let index = self.mbox_index.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cached) = index.get(folder) {
                if &cached.fingerprint == fp {
                    return Ok(Arc::clone(&cached.by_key));
                }
            }
        }
        let built = Arc::new(build_mbox_index(path)?);
        let mut index = self.mbox_index.lock().unwrap_or_else(|p| p.into_inner());
        index.insert(
            folder.to_string(),
            CachedMboxIndex {
                fingerprint: fp.clone(),
                by_key: Arc::clone(&built),
            },
        );
        Ok(built)
    }

    /// Read one Mbox message by key using the cached byte-range index. Only
    /// that message's payload is read and decrypted; the rest of the mbox is
    /// never materialised.
    fn read_mbox_row_by_id(
        &self,
        folder: &str,
        path: &Path,
        id: &str,
        with_raw: bool,
    ) -> StoreResult<Option<StoredMessage>> {
        let fp = Self::fingerprint(path)
            .ok_or_else(|| StoreError::NotFound(format!("folder {}", folder)))?;
        let index = self.mbox_index_for(folder, path, &fp)?;
        let Some(entry) = index.get(id) else {
            return Ok(None);
        };
        let raw = if with_raw {
            let mut file = std::fs::File::open(path)?;
            file.seek(SeekFrom::Start(entry.payload_start as u64))?;
            let len = entry.payload_end.saturating_sub(entry.payload_start);
            let mut payload = vec![0u8; len];
            file.read_exact(&mut payload)?;
            decode_mbox_payload(&payload, entry.raw_len, &self.current_key())?
        } else {
            Vec::new()
        };
        let mut flags = entry.flags;
        if let Some(over) = self
            .flag_overlay_snapshot()
            .0
            .get(folder)
            .and_then(|m| m.get(id))
            .copied()
        {
            flags = over;
        }
        Ok(Some(StoredMessage {
            key: id.to_string(),
            flags,
            date: entry.date,
            raw,
        }))
    }

    // ------------------------------------------------------------ flags overlay

    fn flags_path(&self) -> PathBuf {
        self.root.join(MESSAGE_FLAGS_FILE)
    }

    fn file_stamp(path: &Path) -> TagStamp {
        let md = std::fs::metadata(path).ok()?;
        let d = md
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        Some((d.as_secs() as i64, d.subsec_nanos(), md.len()))
    }

    fn read_flag_overlay_file(&self) -> FlagOverlayMap {
        let path = self.flags_path();
        let Ok(mut bytes) = std::fs::read(&path) else {
            return FlagOverlayMap::default();
        };
        if secure::is_vault_data(&bytes) {
            if let Ok(plain) = secure::open_vault(&self.current_key(), &bytes) {
                bytes = plain;
            } else {
                return FlagOverlayMap::default();
            }
        }
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    fn flag_overlay_snapshot(&self) -> (Arc<FlagOverlayMap>, TagStamp) {
        let stamp = Self::file_stamp(&self.flags_path());
        let mut c = self.flag_overlay.lock().unwrap_or_else(|p| p.into_inner());
        if !c.loaded || c.stamp != stamp {
            c.map = Arc::new(self.read_flag_overlay_file());
            c.stamp = stamp;
            c.loaded = true;
        }
        (Arc::clone(&c.map), c.stamp)
    }

    fn apply_flag_overlay_rows(&self, folder: &str, rows: &mut [StoredMessage]) {
        let (map, _) = self.flag_overlay_snapshot();
        let Some(overrides) = map.get(folder) else {
            return;
        };
        if overrides.is_empty() {
            return;
        }
        for row in rows {
            if let Some(flags) = overrides.get(&row.key) {
                row.flags = *flags;
            }
        }
    }

    fn apply_flag_overlay_metas(&self, folder: &str, metas: &mut [MessageMeta]) {
        let (map, _) = self.flag_overlay_snapshot();
        let Some(overrides) = map.get(folder) else {
            return;
        };
        if overrides.is_empty() {
            return;
        }
        for meta in metas {
            if let Some(flags) = overrides.get(&meta.id) {
                meta.flags = *flags;
            }
        }
    }

    fn mutate_flag_overlay(
        &self,
        folder: &str,
        changes: &[(String, Flags)],
        clear_folder: bool,
    ) -> StoreResult<()> {
        let mut c = self.flag_overlay.lock().unwrap_or_else(|p| p.into_inner());
        let mut map = self.read_flag_overlay_file();
        if clear_folder {
            if map.remove(folder).is_none() {
                return Ok(());
            }
        } else {
            let entry = map.entry(folder.to_string()).or_default();
            for (key, flags) in changes {
                entry.insert(key.clone(), *flags);
            }
        }
        let path = self.flags_path();
        if map.is_empty() {
            let _ = std::fs::remove_file(&path);
            c.map = Arc::new(FlagOverlayMap::new());
            c.stamp = None;
            c.loaded = true;
            return Ok(());
        }
        std::fs::create_dir_all(&self.root)?;
        let plain = serde_json::to_vec(&map).unwrap_or_default();
        let sealed = secure::seal_vault(&self.current_key(), &plain)?;
        write_atomic(&path, &sealed)?;
        c.map = Arc::new(map);
        c.stamp = Self::file_stamp(&path);
        c.loaded = true;
        Ok(())
    }

    fn clear_flag_overlay(&self, folder: &str) -> StoreResult<()> {
        self.mutate_flag_overlay(folder, &[], true)
    }

    fn clear_all_flag_overlays(&self) {
        let _ = std::fs::remove_file(self.flags_path());
        let mut c = self.flag_overlay.lock().unwrap_or_else(|p| p.into_inner());
        c.map = Arc::new(FlagOverlayMap::new());
        c.stamp = None;
        c.loaded = true;
    }

    // ------------------------------------------------------------ delta overlay

    fn delta_path(&self) -> PathBuf {
        self.root.join(MESSAGE_DELTA_FILE)
    }

    fn read_delta_file(&self) -> DeltaOverlayMap {
        let path = self.delta_path();
        let Ok(mut bytes) = std::fs::read(&path) else {
            return DeltaOverlayMap::default();
        };
        if secure::is_vault_data(&bytes) {
            if let Ok(plain) = secure::open_vault(&self.current_key(), &bytes) {
                bytes = plain;
            } else {
                return DeltaOverlayMap::default();
            }
        }
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    fn delta_snapshot(&self) -> (Arc<DeltaOverlayMap>, TagStamp) {
        let stamp = Self::file_stamp(&self.delta_path());
        let mut c = self.delta_overlay.lock().unwrap_or_else(|p| p.into_inner());
        if !c.loaded || c.stamp != stamp {
            c.map = Arc::new(self.read_delta_file());
            c.stamp = stamp;
            c.loaded = true;
        }
        (Arc::clone(&c.map), c.stamp)
    }

    fn mutate_delta(
        &self,
        f: impl FnOnce(&mut DeltaOverlayMap),
    ) -> StoreResult<()> {
        let mut c = self.delta_overlay.lock().unwrap_or_else(|p| p.into_inner());
        let mut map = self.read_delta_file();
        f(&mut map);
        map.removed.retain(|_, v| !v.is_empty());
        map.added.retain(|_, v| !v.is_empty());
        let path = self.delta_path();
        if map.is_empty() {
            let _ = std::fs::remove_file(&path);
            c.map = Arc::new(DeltaOverlayMap::default());
            c.stamp = None;
            c.loaded = true;
            return Ok(());
        }
        std::fs::create_dir_all(&self.root)?;
        let plain = serde_json::to_vec(&map).unwrap_or_default();
        let sealed = secure::seal_vault(&self.current_key(), &plain)?;
        write_atomic(&path, &sealed)?;
        c.map = Arc::new(map);
        c.stamp = Self::file_stamp(&path);
        c.loaded = true;
        Ok(())
    }

    fn delta_added_row(&self, folder: &str, key: &str) -> Option<StoredMessage> {
        let (map, _) = self.delta_snapshot();
        let m = map.added_message(folder, key)?;
        let raw = hex_decode_bytes(&m.raw_hex)?;
        Some(StoredMessage {
            key: m.key.clone(),
            flags: Flags(m.flags),
            date: m.date,
            raw,
        })
    }

    fn delta_is_removed(&self, folder: &str, key: &str) -> bool {
        self.delta_snapshot().0.is_removed(folder, key)
    }

    fn apply_delta_rows(&self, folder: &str, rows: &mut Vec<StoredMessage>) {
        let (map, _) = self.delta_snapshot();
        let removed = map.removed.get(folder);
        if removed.is_some() || map.added.contains_key(folder) {
            if let Some(removed) = removed {
                rows.retain(|row| !removed.iter().any(|k| k == &row.key));
            }
            rows.extend(map.added_rows(folder));
        }
    }

    fn apply_delta_metas(&self, folder: &str, metas: &mut Vec<MessageMeta>) {
        let (map, _) = self.delta_snapshot();
        if !map.removed.contains_key(folder) && !map.added.contains_key(folder) {
            return;
        }
        if let Some(removed) = map.removed.get(folder) {
            metas.retain(|meta| !removed.iter().any(|k| k == &meta.id));
        }
        for row in map.added_rows(folder) {
            metas.push(self.meta_for_row(folder, &row));
        }
    }

    fn clear_delta_folder(&self, folder: &str) -> StoreResult<()> {
        let (map, _) = self.delta_snapshot();
        if !map.removed.contains_key(folder) && !map.added.contains_key(folder) {
            return Ok(());
        }
        self.mutate_delta(|map| map.clear_folder(folder))
    }

    fn clear_all_delta(&self) {
        let _ = std::fs::remove_file(self.delta_path());
        let mut c = self.delta_overlay.lock().unwrap_or_else(|p| p.into_inner());
        c.map = Arc::new(DeltaOverlayMap::default());
        c.stamp = None;
        c.loaded = true;
    }

    fn update_cached_meta_flags(&self, folder: &str, changes: &[(String, Flags)]) {
        if changes.is_empty() {
            return;
        }
        let wanted: HashMap<&str, Flags> = changes.iter().map(|(k, f)| (k.as_str(), *f)).collect();
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = cache.get_mut(folder) {
            let metas = Arc::make_mut(&mut entry.metas);
            for meta in metas.iter_mut() {
                if let Some(flags) = wanted.get(meta.id.as_str()) {
                    meta.flags = *flags;
                }
            }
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
        Self::file_stamp(&self.tags_path())
    }

    /// Current tag map and the sidecar stamp it was read at; re-read
    /// when another process (CLI vs GUI) changed the file.
    fn tag_snapshot(&self) -> (Arc<TagMap>, TagStamp) {
        let stamp = self.tag_file_stamp();
        let mut c = self.tags.lock().unwrap_or_else(|p| p.into_inner());
        if !c.loaded || c.stamp != stamp {
            c.map = Arc::new(self.read_tag_file_encrypted());
            c.stamp = stamp;
            c.loaded = true;
        }
        (Arc::clone(&c.map), c.stamp)
    }

    fn read_tag_file_encrypted(&self) -> TagMap {
        let path = self.tags_path();
        let Ok(mut bytes) = std::fs::read(&path) else {
            return TagMap::default();
        };
        if secure::is_vault_data(&bytes) {
            if let Ok(plain) = secure::open_vault(&self.current_key(), &bytes) {
                bytes = plain;
            } else {
                return TagMap::default();
            }
        }
        serde_json::from_slice(&bytes).unwrap_or_default()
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
        let mut map = self.read_tag_file_encrypted();
        if !f(&mut map) {
            return Ok(());
        }
        std::fs::create_dir_all(&self.root)?;
        let plain = serde_json::to_vec(&map).unwrap();
        let sealed = secure::seal_vault(&self.current_key(), &plain)?;
        write_atomic(&path, &sealed)?;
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
        std::fs::create_dir_all(&self.root)?;
        self.migrate_legacy_maildir()?;
        for f in [
            FOLDER_INBOX,
            FOLDER_SENT,
            FOLDER_DRAFTS,
            FOLDER_TRASH,
            FOLDER_ARCHIVE,
            FOLDER_JUNK,
            FOLDER_OUTBOX,
        ] {
            if !self.folder_exists(f) {
                self.create_folder(f)?;
            }
        }
        Ok(())
    }

    /// Move messages from legacy Maildir folders (`cur/` + `new/`) into
    /// Parquet files. The old folder dir is renamed to `*.maildir-backup`
    /// so no mail is deleted.
    fn migrate_legacy_maildir(&self) -> StoreResult<()> {
        if !self.root.is_dir() {
            return Ok(());
        }
        let mut legacy_dirs: Vec<PathBuf> = Vec::new();
        for entry in std::fs::read_dir(&self.root)? {
            let entry = entry?;
            let p = entry.path();
            if p.is_dir() && p.join("cur").is_dir() && p.join("new").is_dir() {
                legacy_dirs.push(p);
            }
        }
        for dir in legacy_dirs {
            let fname = dir
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if fname.ends_with(".maildir-backup") {
                continue;
            }
            let folder = if fname.eq_ignore_ascii_case(FOLDER_INBOX) {
                FOLDER_INBOX.to_string()
            } else {
                fname.strip_prefix('.').unwrap_or(&fname).replace('.', "/")
            };
            let mut rows: Vec<StoredMessage> = Vec::new();
            for sub in ["cur", "new"] {
                let d = dir.join(sub);
                let Ok(rd) = std::fs::read_dir(&d) else {
                    continue;
                };
                for entry in rd {
                    let entry = entry?;
                    let p = entry.path();
                    if !p.is_file() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let (key, flags) = match name.find([':', ';']) {
                        Some(i) => {
                            let info = &name[i + 1..];
                            let letters = info.split(',').nth(1).unwrap_or(info);
                            (name[..i].to_string(), Flags::from_maildir(letters))
                        }
                        None => (name, Flags::default()),
                    };
                    let date = std::fs::metadata(&p)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or_else(rustbird_mime::now_unix);
                    rows.push(StoredMessage {
                        key,
                        flags,
                        date,
                        raw: std::fs::read(&p)?,
                    });
                }
            }
            if !self.folder_exists(&folder) {
                self.write_rows(&folder, &rows)?;
            }
            let backup = dir.with_file_name(format!(
                "{}.maildir-backup",
                dir.file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ));
            if !backup.exists() {
                let _ = std::fs::rename(&dir, &backup);
            }
        }
        Ok(())
    }

    /// Import leftover Thunderbird mbox folders (Local Folders + IMAP/POP
    /// account mail) into this Parquet store. Safe to call on every start:
    /// per-file offsets in `.rustbird-thunderbird.json` make it incremental
    /// and prevent duplicate imports. Returns counts for the UI.
    pub fn migrate_thunderbird(&self) -> StoreResult<ThunderbirdMigration> {
        let roots = discover_thunderbird_profile_dirs();
        self.migrate_thunderbird_from_roots(&roots)
    }

    /// Explicit-profile variant of [`Store::migrate_thunderbird`] (also used
    /// by tests with a prepared profile directory).
    pub fn migrate_thunderbird_from_roots(
        &self,
        profile_dirs: &[PathBuf],
    ) -> StoreResult<ThunderbirdMigration> {
        let mut summary = ThunderbirdMigration::default();
        let state_path = self.root.join(THUNDERBIRD_STATE_FILE);
        let mut state: ThunderbirdState = std::fs::read(&state_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut changed = false;
        let mut folder_remaps: Vec<(String, String)> = Vec::new();
        for profile in profile_dirs {
            if !profile.is_dir() {
                continue;
            }
            summary.profiles += 1;
            let email_prefixes = thunderbird_email_prefixes(profile);
            for container in ["Mail", "ImapMail"] {
                let container_dir = profile.join(container);
                let Ok(rd) = std::fs::read_dir(&container_dir) else {
                    continue;
                };
                let mut accounts: Vec<PathBuf> = rd
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect();
                accounts.sort();
                for account_dir in accounts {
                    let account_name = account_dir
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let is_local = account_name.eq_ignore_ascii_case("Local Folders")
                        || account_name.eq_ignore_ascii_case("Local Folders-1");
                    let mut mboxes = Vec::new();
                    collect_thunderbird_mboxes(&account_dir, &[], &mut mboxes);
                    mboxes.sort_by(|a, b| a.0.cmp(&b.0));
                    for (path, segments) in mboxes {
                        let key = path.to_string_lossy().into_owned();
                        let Ok(meta) = std::fs::metadata(&path) else {
                            continue;
                        };
                        let len = meta.len();
                        let prev = state.files.get(&key).cloned();
                        let folder = thunderbird_folder_name(
                            &account_name,
                            is_local,
                            &segments,
                            &email_prefixes,
                        );
                        let remapped = prev
                            .as_ref()
                            .is_some_and(|p| !p.folder.is_empty() && p.folder != folder);
                        if remapped {
                            if let Some(p) = prev.as_ref() {
                                folder_remaps.push((p.folder.clone(), folder.clone()));
                            }
                            if let Some(entry) = state.files.get_mut(&key) {
                                entry.folder = folder.clone();
                                entry.offset = 0;
                            }
                            changed = true;
                        }
                        let start = if remapped {
                            0
                        } else {
                            prev.as_ref()
                                .map(|p| p.offset)
                                .filter(|&o| o <= len)
                                .unwrap_or(0)
                        };
                        if start >= len && start > 0 {
                            continue;
                        }
                        let data = if start == 0 {
                            match std::fs::read(&path) {
                                Ok(d) => d,
                                Err(_) => continue,
                            }
                        } else {
                            use std::io::{Read, Seek, SeekFrom};
                            let Ok(mut f) = std::fs::File::open(&path) else {
                                continue;
                            };
                            if f.seek(SeekFrom::Start(start)).is_err() {
                                continue;
                            }
                            let mut buf = Vec::new();
                            if f.read_to_end(&mut buf).is_err() {
                                continue;
                            }
                            buf
                        };
                        let bytes = &data[..];
                        let Some(skip) = bytes.iter().position(|b| !b.is_ascii_whitespace()) else {
                            state.files.insert(
                                key,
                                ThunderbirdFileState {
                                    offset: len,
                                    folder: folder.clone(),
                                },
                            );
                            changed = true;
                            continue;
                        };
                        let n = self.import_mbox(&folder, &bytes[skip..])?;
                        summary.files += 1;
                        summary.messages += n;
                        if !summary.folders.iter().any(|f| f == &folder) {
                            summary.folders.push(folder.clone());
                        }
                        state.files.insert(
                            key,
                            ThunderbirdFileState {
                                offset: len,
                                folder,
                            },
                        );
                        changed = true;
                    }
                }
            }
        }
        if !folder_remaps.is_empty() {
            // Folders are now owned per account (`<account-prefix>/<folder>`).
            // Remapped sources were re-imported from offset 0 into their new
            // namespaced folders; drop old parquet files no longer targeted
            // by any source.
            let targeted: HashSet<String> =
                state.files.values().map(|f| f.folder.clone()).collect();
            let mut stale: Vec<String> = Vec::new();
            for (old, new) in folder_remaps {
                if old != new && !targeted.contains(&old) && !stale.contains(&old) {
                    stale.push(old);
                }
            }
            for old in stale {
                let _ = self.remove_folder_all_formats(&old);
            }
        }
        if changed {
            let _ = std::fs::create_dir_all(&self.root);
            let _ = write_atomic(
                &state_path,
                &serde_json::to_vec_pretty(&state).unwrap_or_default(),
            );
        }
        Ok(summary)
    }

    pub fn folder_exists(&self, name: &str) -> bool {
        self.folder_paths(name)
            .map(|paths| paths.iter().any(|(_, p)| p.exists()))
            .unwrap_or(false)
    }

    pub fn create_folder(&self, name: &str) -> StoreResult<()> {
        if !self.folder_exists(name) {
            self.write_rows(name, &[])?;
        }
        Ok(())
    }

    /// Folder names (display form, without leading dot), Inbox first.
    pub fn list_folders(&self) -> StoreResult<Vec<String>> {
        let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
        self.list_folders_locked()
    }

    fn list_folders_locked(&self) -> StoreResult<Vec<String>> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut names: Vec<String> = Vec::new();
        if self.folder_exists(FOLDER_INBOX) {
            seen.insert(FOLDER_INBOX.to_string());
            names.push(FOLDER_INBOX.to_string());
        }
        if self.root.is_dir() {
            for entry in std::fs::read_dir(&self.root)? {
                let entry = entry?;
                let p = entry.path();
                let fname = entry.file_name().to_string_lossy().into_owned();
                if fname.contains(".tmp") || fname.contains(".old-") {
                    continue;
                }
                let stem = if p.is_dir() {
                    match fname.strip_suffix(".maildir") {
                        Some(s) => s,
                        None => continue,
                    }
                } else if p.is_file() {
                    match fname
                        .strip_suffix(".parquet")
                        .or_else(|| fname.strip_suffix(".mbox"))
                        .or_else(|| fname.strip_suffix(".sqlite"))
                        .or_else(|| fname.strip_suffix(".cas"))
                    {
                        Some(s) => s,
                        None => continue,
                    }
                } else {
                    continue;
                };
                let display = folder_display_name(stem);
                if display.is_empty() || !seen.insert(display.clone()) {
                    continue;
                }
                names.push(display);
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
        if !self.remove_folder_all_formats(name)? {
            return Err(StoreError::NotFound(format!("folder {}", name)));
        }
        let _ = self.clear_flag_overlay(name);
        let _ = self.clear_delta_folder(name);
        let db_path = gloda::gloda_db_path(&self.root);
        if db_path.is_file() {
            if let Ok(mut g) = gloda::Gloda::open(&db_path) {
                let _ = g.forget_folder(name);
            }
        }
        self.record_op(OutboundOp::FolderDelete {
            name: name.to_string(),
        });
        Ok(())
    }

    /// Resolve a possibly-prefix id within a folder.
    pub fn resolve_id(&self, folder: &str, prefix: &str) -> StoreResult<String> {
        let (format, path) = {
            let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
            self.resolve_folder(folder)?
        };
        let mut prefix_hits: Vec<String> = Vec::new();
        let mut contains_hits: Vec<String> = Vec::new();
        if matches!(
            format,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) {
            let fp = Self::fingerprint(&path)
                .ok_or_else(|| StoreError::NotFound(format!("folder {}", folder)))?;
            let (index, _reader) = self.parquet_index_for(folder, &path, &fp)?;
            let (delta, _) = self.delta_snapshot();
            let removed = delta.removed.get(folder);
            let mut keys: Vec<String> = index
                .keys()
                .filter(|k| !removed.is_some_and(|r| r.iter().any(|x| x == *k)))
                .cloned()
                .collect();
            if let Some(added) = delta.added.get(folder) {
                for m in added {
                    keys.push(m.key.clone());
                }
            }
            keys.sort_unstable();
            keys.dedup();
            for k in keys {
                if k == prefix {
                    return Ok(k);
                }
                if k.starts_with(prefix) {
                    prefix_hits.push(k.clone());
                }
                if k.contains(prefix) {
                    contains_hits.push(k);
                }
            }
        } else {
            for row in self.read_rows(folder)? {
                let k = row.key;
                if k == prefix {
                    return Ok(k);
                }
                if k.starts_with(prefix) {
                    prefix_hits.push(k.clone());
                }
                if k.contains(prefix) {
                    contains_hits.push(k);
                }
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

    /// (total, unread) from row flags only.
    pub fn folder_stats(&self, folder: &str) -> StoreResult<(usize, usize)> {
        let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
        let (format, path) = self.resolve_folder(folder)?;
        if format == StorageFormat::Sqlite {
            if let Ok(flags) = format_sqlite_flags(&path) {
                let total = flags.len();
                let unread = flags.iter().filter(|(_, f)| f.is_unread()).count();
                return Ok((total, unread));
            }
        }
        if matches!(
            format,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) {
            if let Ok(mut map) = read_parquet_flags_map(&path) {
                let (overlay, _) = self.flag_overlay_snapshot();
                if let Some(overrides) = overlay.get(folder) {
                    for (key, flags) in overrides {
                        if let Some(slot) = map.get_mut(key) {
                            *slot = *flags;
                        }
                    }
                }
                let (delta, _) = self.delta_snapshot();
                if let Some(removed) = delta.removed.get(folder) {
                    for key in removed {
                        map.remove(key);
                    }
                }
                for row in delta.added_rows(folder) {
                    map.insert(row.key, row.flags);
                }
                let total = map.len();
                let unread = map.values().filter(|f| f.is_unread()).count();
                return Ok((total, unread));
            }
        }
        let rows = self.read_rows_format_locked(folder, format, &path, false)?;
        let total = rows.len();
        let unread = rows.iter().filter(|r| r.flags.is_unread()).count();
        Ok((total, unread))
    }

    /// Add a raw RFC 5322 message; returns its key.
    pub fn add_message(&self, folder: &str, raw: &[u8], flags: Flags) -> StoreResult<String> {
        if !self.folder_exists(folder) {
            return Err(StoreError::NotFound(format!("folder {}", folder)));
        }
        // Route through the batch path so appending to a large Parquet
        // folder streams instead of materialising the whole mailbox.
        let keys = self.add_messages_raw_owned(folder, vec![(raw.to_vec(), flags)])?;
        Ok(keys.into_iter().next().unwrap_or_default())
    }

    /// Append a batch of raw messages in one folder rewrite. IMAP sync
    /// uses this for backlogs so fetching N messages does not rewrite the
    /// whole folder N times. Large Parquet folders stream old rows chunk by
    /// chunk so appending does not materialize the whole mailbox in RAM.
    pub fn add_messages_raw(
        &self,
        folder: &str,
        messages: &[(Vec<u8>, Flags)],
    ) -> StoreResult<Vec<String>> {
        self.add_messages_raw_owned(
            folder,
            messages
                .iter()
                .map(|(raw, flags)| (raw.clone(), *flags))
                .collect(),
        )
    }

    /// Owned-buffer variant for sync: fetched literals move straight into
    /// the batch instead of being copied again.
    pub fn add_messages_raw_owned(
        &self,
        folder: &str,
        messages: Vec<(Vec<u8>, Flags)>,
    ) -> StoreResult<Vec<String>> {
        if messages.is_empty() {
            return Ok(Vec::new());
        }
        let date = rustbird_mime::now_unix();
        let mut keys = Vec::with_capacity(messages.len());
        let mut additions = Vec::with_capacity(messages.len());
        for (raw, flags) in messages {
            let key = unique_name();
            additions.push(StoredMessage {
                key: key.clone(),
                flags,
                date,
                raw,
            });
            keys.push(key);
        }
        let (format, path, large) = {
            let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
            let (format, path) = self.resolve_folder(folder)?;
            let large = matches!(
                format,
                StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
            ) && std::fs::metadata(&path)
                .map(|m| m.len() > 64 * 1024 * 1024)
                .unwrap_or(false);
            (format, path, large)
        };
        if large {
            let key = self.current_key();
            let mode = self.encryption_mode();
            let wk = match mode {
                EncryptionMode::None => None,
                mode => Some((&key, mode)),
            };
            let (overlay, _) = self.flag_overlay_snapshot();
            let flag_updates: Vec<(String, Flags)> = overlay
                .get(folder)
                .map(|m| m.iter().map(|(k, f)| (k.clone(), *f)).collect())
                .unwrap_or_default();
            let (delta, _) = self.delta_snapshot();
            let remove_keys: std::collections::HashSet<String> = delta
                .removed
                .get(folder)
                .map(|v| v.iter().cloned().collect())
                .unwrap_or_default();
            let mut all_additions = delta.added_rows(folder);
            all_additions.extend(additions);
            rewrite_parquet_streaming(
                &path,
                &all_additions,
                &flag_updates,
                &remove_keys,
                &key,
                wk,
            )?;
            self.clear_folder_caches(folder);
            let _ = self.clear_flag_overlay(folder);
            let _ = self.clear_delta_folder(folder);
            gloda::invalidate_folder_state(&gloda::gloda_db_path(&self.root), folder);
            return Ok(keys);
        }
        let _ = format;
        let mut rows = self.read_rows(folder)?;
        rows.extend(additions);
        self.write_rows(folder, &rows)?;
        Ok(keys)
    }

    /// Read a streamed message into the folder; returns its key.
    pub fn add_message_reader(
        &self,
        folder: &str,
        reader: &mut dyn Read,
        flags: Flags,
    ) -> StoreResult<String> {
        let mut raw = Vec::new();
        reader.read_to_end(&mut raw)?;
        self.add_message(folder, &raw, flags)
    }

    /// Accurate attachment presence without decoding any part: multipart
    /// messages get a part-header scan; single-part messages use their
    /// top-level disposition/content-type.
    fn has_attachment_bytes(headers: &[(String, String)], body: &[u8]) -> bool {
        if let Some(boundary) = rustbird_mime::multipart_boundary(headers) {
            let mut cur = Cursor::new(body);
            return rustbird_mime::parts_have_attachment(&mut cur, &boundary);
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
            if ct.contains("text/calendar") || (ct.contains("name=") && !ct.contains("text/")) {
                return true;
            }
        }
        false
    }

    fn meta_for_row(&self, folder: &str, row: &StoredMessage) -> MessageMeta {
        let head_end = rustbird_mime::header_block_end(&row.raw).min(row.raw.len());
        let (head, body) = row.raw.split_at(head_end);
        let msg = rustbird_mime::parse_message_meta(head);
        let mut meta = msg.meta();
        meta.id = row.key.clone();
        meta.folder = Arc::from(folder);
        meta.flags = row.flags;
        meta.has_attachments = Self::has_attachment_bytes(&msg.headers, body);
        meta.size = row.raw.len() as u64;
        if meta.internal_date.is_none() {
            meta.internal_date = Some(row.date);
        }
        meta
    }

    fn load_metas(&self, folder: &str) -> StoreResult<Arc<Vec<MessageMeta>>> {
        let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
        let (format, path) = self.resolve_folder(folder)?;
        let fp = Self::fingerprint_path(&path, format)
            .ok_or_else(|| StoreError::NotFound(format!("folder {}", folder)))?;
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
        let fast = if matches!(
            format,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) && parquet_is_large(&path)
        {
            // Reuse the cached reader here so opening the folder also warms
            // single-message reads instead of parsing the footer again.
            let (_index, reader) = self.parquet_index_for(folder, &path, &fp)?;
            read_parquet_meta_fast(&reader, folder)?
        } else {
            None
        };
        let mut out: Vec<MessageMeta> = if let Some(mut metas) = fast {
            self.apply_flag_overlay_metas(folder, &mut metas);
            self.apply_delta_metas(folder, &mut metas);
            metas
        } else {
            let rows = self.read_rows_format_locked(folder, format, &path, true)?;
            rows.iter().map(|r| self.meta_for_row(folder, r)).collect()
        };
        out.sort_by_key(|m| std::cmp::Reverse(m.effective_date()));
        let arc = Arc::new(Self::with_tags(&out, &tag_map));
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

    /// Global newest-first page across all folders.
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
        let (format, path) = {
            let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
            self.resolve_folder(folder)?
        };
        if let Some(row) = self.delta_added_row(folder, id) {
            let mut m = rustbird_mime::parse_message_lazy_attachments(&row.raw);
            m.tags = self.tags_of(&row.key);
            m.id = row.key.clone();
            m.folder = folder.to_string();
            m.flags = row.flags;
            m.size = row.raw.len() as u64;
            m.internal_date = Some(row.date);
            return Ok(m);
        }
        if self.delta_is_removed(folder, id) {
            return Err(StoreError::NotFound(format!("message {} in {}", id, folder)));
        }
        let fingerprint = Self::fingerprint_path(&path, format)
            .ok_or_else(|| StoreError::NotFound(format!("folder {}", folder)))?;
        let tag_stamp = self.tag_file_stamp();
        if let Some(cached) = self
            .message_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(folder, id, &fingerprint, tag_stamp)
        {
            return Ok((*cached).clone());
        }
        let mut row = if matches!(
            format,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) {
            self.read_parquet_row_by_id(folder, &path, id, true)?
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))?
        } else if format == StorageFormat::Sqlite {
            format_read_sqlite_row(&path, id, &self.current_key(), true)?
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))?
        } else if format == StorageFormat::Mbox {
            self.read_mbox_row_by_id(folder, &path, id, true)?
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))?
        } else if format == StorageFormat::Folder {
            format_read_folder_row(&path, id, &self.current_key(), true)?
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))?
        } else if format == StorageFormat::Cas {
            format_read_cas_row(&path, id, &self.current_key(), true)?
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))?
        } else {
            let rows = self.read_rows(folder)?;
            rows.into_iter()
                .find(|r| r.key == id)
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))?
        };
        if matches!(format, StorageFormat::Folder | StorageFormat::Cas) {
            if let Some(over) = self
                .flag_overlay_snapshot()
                .0
                .get(folder)
                .and_then(|m| m.get(id))
                .copied()
            {
                row.flags = over;
            }
        }
        let mut m = rustbird_mime::parse_message_lazy_attachments(&row.raw);
        m.tags = self.tags_of(&row.key);
        m.id = row.key.clone();
        m.folder = folder.to_string();
        m.flags = row.flags;
        m.size = row.raw.len() as u64;
        m.internal_date = Some(row.date);
        let cached = Arc::new(m.clone());
        self.message_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                folder,
                id.to_string(),
                CachedMessage {
                    fingerprint,
                    tag_stamp,
                    message: cached,
                },
            );
        Ok(m)
    }

    /// Warm the decoded-message cache for a small list of keys (normally the
    /// neighbors of the selected row) so keyboard navigation is instant.
    pub fn prefetch_messages(&self, folder: &str, ids: &[String]) {
        for id in ids {
            let _ = self.read_message(folder, id);
        }
    }

    fn update_cached_message_flags(&self, folder: &str, id: &str, flags: Flags) {
        let mut cache = self.message_cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = cache.entries.get_mut(&(folder.to_string(), id.to_string())) {
            Arc::make_mut(&mut entry.message).flags = flags;
        }
    }

    /// Decode exactly one attachment (by `part_index` from a lazy
    /// [`Store::read_message`]) from the stored raw message.
    pub fn read_attachment(
        &self,
        folder: &str,
        id: &str,
        part_index: usize,
    ) -> StoreResult<Attachment> {
        let raw = self.read_raw(folder, id)?;
        rustbird_mime::parse_attachment(&raw, part_index).ok_or_else(|| {
            StoreError::NotFound(format!("attachment {} in {}#{}", part_index, folder, id))
        })
    }

    pub fn read_raw(&self, folder: &str, id: &str) -> StoreResult<Vec<u8>> {
        let (format, path) = {
            let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
            self.resolve_folder(folder)?
        };
        if let Some(row) = self.delta_added_row(folder, id) {
            return Ok(row.raw);
        }
        if self.delta_is_removed(folder, id) {
            return Err(StoreError::NotFound(format!("message {} in {}", id, folder)));
        }
        if matches!(
            format,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) {
            return self
                .read_parquet_row_by_id(folder, &path, id, true)?
                .map(|r| r.raw)
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)));
        }
        if format == StorageFormat::Sqlite {
            return format_read_sqlite_row(&path, id, &self.current_key(), true)?
                .map(|r| r.raw)
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)));
        }
        if format == StorageFormat::Mbox {
            return self
                .read_mbox_row_by_id(folder, &path, id, true)?
                .map(|r| r.raw)
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)));
        }
        if format == StorageFormat::Folder {
            return format_read_folder_row(&path, id, &self.current_key(), true)?
                .map(|r| r.raw)
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)));
        }
        if format == StorageFormat::Cas {
            return format_read_cas_row(&path, id, &self.current_key(), true)?
                .map(|r| r.raw)
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)));
        }
        let rows = self.read_rows(folder)?;
        rows.into_iter()
            .find(|r| r.key == id)
            .map(|r| r.raw)
            .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))
    }

    /// Single-pass search at the Parquet row level.
    pub fn search_folder(&self, folder: &str, q: &SearchQuery) -> StoreResult<Vec<MessageMeta>> {
        Ok(self.search_folder_inner(folder, q, None, None, true)?.0)
    }

    /// Folder search that stops early when cancel is set. The caller is
    /// expected to discard partial results when it cancels (the UI compares
    /// a generation counter), so this keeps interactive typing responsive
    /// even while a large folder is still being scanned.
    pub fn search_folder_cancellable(
        &self,
        folder: &str,
        q: &SearchQuery,
        cancel: &AtomicBool,
    ) -> StoreResult<Vec<MessageMeta>> {
        // Interactive search never spends time building the index inline:
        // an up-to-date index is used, otherwise the plain scan runs.
        Ok(self
            .search_folder_inner(folder, q, None, Some(cancel), false)?
            .0)
    }

    /// Build (or refresh) the in-memory lowercased body-text index for one
    /// folder from the Gloda index. Returns the number of indexed messages.
    /// The caller normally runs this on a background thread after reconcile.
    pub fn prewarm_search_text_index(&self, folder: &str) -> StoreResult<usize> {
        let (format, path) = {
            let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
            self.resolve_folder(folder)?
        };
        let fingerprint = Self::fingerprint_path(&path, format)
            .ok_or_else(|| StoreError::NotFound(format!("folder {}", folder)))?;
        if let Some(entry) = self
            .text_index
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entries
            .get(folder)
        {
            if entry.fingerprint == fingerprint {
                return Ok(entry.entries.len());
            }
        }
        let db_path = gloda::gloda_db_path(&self.root);
        let gloda = gloda::Gloda::open(&db_path)?;
        if !gloda.is_fresh(self, folder) {
            return Err(StoreError::Invalid("gloda index not fresh".into()));
        }
        let entries = Arc::new(gloda.folder_body_texts(self, folder)?);
        let len = entries.len();
        let bytes = entries.iter().fold(0usize, |acc, (key, body)| {
            acc.saturating_add(key.len()).saturating_add(body.len())
        });
        self.text_index
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                folder.to_string(),
                TextIndexEntry {
                    fingerprint,
                    entries,
                    bytes,
                },
            );
        Ok(len)
    }

    /// Fast body-text match for the quick filter using the warmed in-memory
    /// index. Returns `None` when the index is missing or stale so the caller
    /// falls back to the exact folder search scan.
    pub fn search_text_ids_cancellable(
        &self,
        folder: &str,
        needle_lower: &str,
        cancel: &AtomicBool,
    ) -> StoreResult<Option<HashSet<String>>> {
        if needle_lower.is_empty() {
            return Ok(Some(HashSet::new()));
        }
        let (format, path) = {
            let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
            self.resolve_folder(folder)?
        };
        let Some(fingerprint) = Self::fingerprint_path(&path, format) else {
            return Ok(None);
        };
        let entries = {
            let cache = self.text_index.lock().unwrap_or_else(|p| p.into_inner());
            cache
                .entries
                .get(folder)
                .filter(|e| e.fingerprint == fingerprint)
                .map(|e| Arc::clone(&e.entries))
        };
        let Some(entries) = entries else {
            return Ok(None);
        };
        let needle = needle_lower.to_lowercase();
        let mut ids = HashSet::new();
        for (i, (key, body)) in entries.iter().enumerate() {
            if i & 255 == 0 && cancel.load(Ordering::Relaxed) {
                break;
            }
            if body.contains(&needle) {
                ids.insert(key.clone());
            }
        }
        Ok(Some(ids))
    }

    /// Like [`Store::search_folder`] but stops once `cap` matches are
    /// collected. Returns (metas, truncated).
    pub fn search_folder_limited(
        &self,
        folder: &str,
        q: &SearchQuery,
        cap: usize,
    ) -> StoreResult<(Vec<MessageMeta>, bool)> {
        self.search_folder_inner(folder, q, Some(cap.max(1)), None, true)
    }

    fn search_folder_inner(
        &self,
        folder: &str,
        q: &SearchQuery,
        cap: Option<usize>,
        cancel: Option<&AtomicBool>,
        allow_reconcile: bool,
    ) -> StoreResult<(Vec<MessageMeta>, bool)> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok((Vec::new(), true));
        }
        let db_path = gloda::gloda_db_path(&self.root);
        if allow_reconcile || db_path.is_file() {
            if let Ok(mut gloda) = gloda::Gloda::open(&db_path) {
                if allow_reconcile && !gloda.is_fresh(self, folder) {
                    let _ = gloda.reconcile(self, Some(folder));
                }
                if gloda.is_fresh(self, folder) {
                    let tag_map = self.tag_map();
                    if let Some(res) = gloda.search_folder(
                        self,
                        folder,
                        q,
                        &tag_map,
                        cap.unwrap_or(usize::MAX),
                        cancel,
                    ) {
                        return res;
                    }
                }
            }
        }
        let mut out: Vec<MessageMeta> = Vec::new();
        let mut truncated = false;
        let tag_map = self.tag_map();
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok((out, true));
        }
        self.for_each_row(folder, |row| {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                truncated = true;
                return Ok(false);
            }
            if cap.is_some_and(|c| out.len() >= c) {
                truncated = true;
                return Ok(false);
            }
            let mut meta = self.meta_for_row(folder, &row);
            meta.tags = tag_map.get(&meta.id).cloned().unwrap_or_default();
            if !q.needs_body() {
                if q.matches_meta(&meta) {
                    out.push(meta);
                }
                return Ok(true);
            }
            if !q.matches_meta_lenient(&meta) {
                return Ok(true);
            }
            let full = rustbird_mime::parse_message_lazy_attachments(&row.raw);
            meta.has_attachments = !full.attachments.is_empty();
            let mut view = full;
            view.flags = row.flags;
            view.tags = meta.tags.clone();
            if q.matches_message(&view) {
                out.push(meta);
            }
            Ok(true)
        })?;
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

    /// Cross-folder search with a global result cap and a cancellation flag.
    /// Interactive search uses this so typing another character can abandon
    /// a scan over hundreds of megabytes of mail without piling up workers.
    pub fn search_all_cancellable(
        &self,
        q: &SearchQuery,
        cap: usize,
        cancel: &AtomicBool,
    ) -> StoreResult<(Vec<MessageMeta>, bool)> {
        let cap = cap.max(1);
        let folders = self.list_folders()?;
        if folders.is_empty() {
            return Ok((Vec::new(), false));
        }
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 4)
            .min(folders.len());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let collected: Mutex<Vec<FolderSearchResult>> =
            Mutex::new(Vec::with_capacity(folders.len()));
        let mut truncated = false;
        if workers <= 1 {
            for f in &folders {
                if cancel.load(Ordering::Relaxed) {
                    truncated = true;
                    break;
                }
                let res = self.search_folder_inner(f, q, Some(cap), Some(cancel), false);
                match res {
                    Ok((metas, hit)) => {
                        truncated |= hit;
                        collected
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(Ok((metas, hit)));
                    }
                    Err(e) => collected
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(Err(e)),
                }
            }
        } else {
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| loop {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        if idx >= folders.len() {
                            break;
                        }
                        let res = self.search_folder_inner(
                            &folders[idx],
                            q,
                            Some(cap),
                            Some(cancel),
                            false,
                        );
                        match res {
                            Ok((metas, hit)) => {
                                collected
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .push(Ok((metas, hit)));
                            }
                            Err(e) => collected
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .push(Err(e)),
                        }
                    });
                }
            });
        }
        let mut out: Vec<MessageMeta> = Vec::new();
        for (mut metas, hit) in collected
            .into_inner()
            .unwrap_or_else(|p| p.into_inner())
            .into_iter()
            .flatten()
        {
            truncated |= hit;
            out.append(&mut metas);
        }
        if cancel.load(Ordering::Relaxed) {
            truncated = true;
        }
        out.sort_by_key(|m| std::cmp::Reverse(m.effective_date()));
        if out.len() > cap {
            out.truncate(cap);
            truncated = true;
        }
        Ok((out, truncated))
    }

    /// Cross-folder search stopping each folder after `cap` matches.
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

    /// Flags of every message in `folder`, keyed by message key.
    pub fn flags_by_key(&self, folder: &str) -> StoreResult<HashMap<String, Flags>> {
        let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
        let (format, path) = self.resolve_folder(folder)?;
        if matches!(
            format,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) {
            let map = Self::fingerprint(&path)
                .and_then(|fp| self.parquet_index_for(folder, &path, &fp).ok())
                .and_then(|(_index, reader)| read_parquet_flags_map_from(&reader).ok())
                .or_else(|| read_parquet_flags_map(&path).ok());
            if let Some(mut map) = map {
                let (overlay, _) = self.flag_overlay_snapshot();
                if let Some(overrides) = overlay.get(folder) {
                    for (key, flags) in overrides {
                        if let Some(slot) = map.get_mut(key) {
                            *slot = *flags;
                        }
                    }
                }
                let (delta, _) = self.delta_snapshot();
                if let Some(removed) = delta.removed.get(folder) {
                    for key in removed {
                        map.remove(key);
                    }
                }
                for row in delta.added_rows(folder) {
                    map.insert(row.key, row.flags);
                }
                return Ok(map);
            }
        }
        let mut out = HashMap::new();
        for row in self.read_rows_format_locked(folder, format, &path, false)? {
            out.insert(row.key, row.flags);
        }
        Ok(out)
    }

    /// Message keys paired with their Message-ID header in `folder`.
    /// ZeroDuck-shaped Parquet reads the metadata column without touching
    /// raw bodies; other formats parse headers from the rows.
    pub fn message_ids(&self, folder: &str) -> StoreResult<Vec<(String, String)>> {
        let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
        let (format, path) = self.resolve_folder(folder)?;
        if matches!(
            format,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) {
            let cached_cols = Self::fingerprint(&path)
                .and_then(|fp| self.parquet_index_for(folder, &path, &fp).ok())
                .map(|(_index, reader)| {
                    read_parquet_string_columns_from(&reader, &["key", "message_id"])
                })
                .transpose()?
                .flatten();
            let cols = match cached_cols {
                Some(cols) => Some(cols),
                None => read_parquet_string_columns(&path, &["key", "message_id"])?,
            };
            let mut out = if let Some(mut cols) = cols {
                let mids = cols.pop().unwrap_or_default();
                let keys = cols.pop().unwrap_or_default();
                keys.into_iter().zip(mids).collect::<Vec<_>>()
            } else {
                read_parquet_message_ids_stream(&path, &self.current_key())?
            };
            let (delta, _) = self.delta_snapshot();
            if let Some(removed) = delta.removed.get(folder) {
                out.retain(|(key, _)| !removed.iter().any(|k| k == key));
            }
            for row in delta.added_rows(folder) {
                let head_end = rustbird_mime::header_block_end(&row.raw).min(row.raw.len());
                let mid = rustbird_mime::parse_message_meta(&row.raw[..head_end])
                    .message_id
                    .unwrap_or_default();
                out.push((row.key, mid));
            }
            return Ok(out);
        }
        let rows = self.read_rows_format_locked(folder, format, &path, true)?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let head_end = rustbird_mime::header_block_end(&row.raw).min(row.raw.len());
                let mid = rustbird_mime::parse_message_meta(&row.raw[..head_end])
                    .message_id
                    .unwrap_or_default();
                (row.key, mid)
            })
            .collect())
    }

    /// Rewrite a large ZeroDuck Parquet folder streaming through rows so
    /// header metadata columns (message dates, addresses, message ids) are
    /// regenerated from the raw messages with current parsing rules.
    pub fn repair_folder_metadata(&self, folder: &str) -> StoreResult<bool> {
        let (format, path) = {
            let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
            self.resolve_folder(folder)?
        };
        if !matches!(
            format,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) || !parquet_is_large(&path)
        {
            return Ok(false);
        }
        let store_key = self.current_key();
        let mode = self.encryption_mode();
        let wk = match mode {
            EncryptionMode::None => None,
            mode => Some((&store_key, mode)),
        };
        let (overlay, _) = self.flag_overlay_snapshot();
        let flag_updates: Vec<(String, Flags)> = overlay
            .get(folder)
            .map(|m| m.iter().map(|(k, f)| (k.clone(), *f)).collect())
            .unwrap_or_default();
        let (delta, _) = self.delta_snapshot();
        let remove_keys: std::collections::HashSet<String> = delta
            .removed
            .get(folder)
            .map(|v| v.iter().cloned().collect())
            .unwrap_or_default();
        let additions = delta.added_rows(folder);
        rewrite_parquet_streaming(
            &path,
            &additions,
            &flag_updates,
            &remove_keys,
            &store_key,
            wk,
        )?;
        self.clear_folder_caches(folder);
        let _ = self.clear_flag_overlay(folder);
        let _ = self.clear_delta_folder(folder);
        gloda::invalidate_folder_state(&gloda::gloda_db_path(&self.root), folder);
        Ok(true)
    }

    fn update_flags(
        &self,
        folder: &str,
        id: &str,
        f: impl FnOnce(&mut Flags),
    ) -> StoreResult<Flags> {
        let (format, path) = {
            let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
            self.resolve_folder(folder)?
        };
        if matches!(
            format,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) && format == self.storage_format()
        {
            if let Some(mut row) = self.delta_added_row(folder, id) {
                let mut flags = row.flags;
                f(&mut flags);
                if flags != row.flags {
                    row.flags = flags;
                    let (res, _) = (self.mutate_delta(|map| {
                        map.set_added_flags(folder, id, flags);
                    }), ());
                    res?;
                    let change = [(id.to_string(), flags)];
                    self.update_cached_meta_flags(folder, &change);
                    self.update_cached_message_flags(folder, id, flags);
                    let db_path = gloda::gloda_db_path(&self.root);
                    if db_path.is_file() {
                        if let Ok(mut g) = gloda::Gloda::open(&db_path) {
                            let _ = g.update_folder_flags(self, folder, id, flags);
                        }
                    }
                }
                return Ok(flags);
            }
            if self.delta_is_removed(folder, id) {
                return Err(StoreError::NotFound(format!("message {} in {}", id, folder)));
            }
            // Read only this row's small flag/date columns; the raw bodies
            // are not touched, and the edit goes to the encrypted overlay
            // instead of rewriting the whole Parquet folder.
            let row = self
                .read_parquet_row_by_id(folder, &path, id, false)?
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))?;
            let mut flags = row.flags;
            f(&mut flags);
            if flags != row.flags {
                let change = [(id.to_string(), flags)];
                self.mutate_flag_overlay(folder, &change, false)?;
                self.update_cached_meta_flags(folder, &change);
                self.update_cached_message_flags(folder, id, flags);
                let db_path = gloda::gloda_db_path(&self.root);
                if db_path.is_file() {
                    if let Ok(mut g) = gloda::Gloda::open(&db_path) {
                        let _ = g.update_folder_flags(self, folder, id, flags);
                    }
                }
            }
            return Ok(flags);
        }
        if format == StorageFormat::Mbox && format == self.storage_format() {
            let row = self
                .read_mbox_row_by_id(folder, &path, id, false)?
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))?;
            let mut flags = row.flags;
            f(&mut flags);
            if flags != row.flags {
                let change = [(id.to_string(), flags)];
                self.mutate_flag_overlay(folder, &change, false)?;
                self.update_cached_meta_flags(folder, &change);
                self.update_cached_message_flags(folder, id, flags);
                let db_path = gloda::gloda_db_path(&self.root);
                if db_path.is_file() {
                    if let Ok(mut g) = gloda::Gloda::open(&db_path) {
                        let _ = g.update_folder_flags(self, folder, id, flags);
                    }
                }
            }
            return Ok(flags);
        }
        if format == StorageFormat::Sqlite {
            let _write_guard = self.io_lock.write().unwrap_or_else(|p| p.into_inner());
            let row = format_read_sqlite_row(&path, id, &self.current_key(), false)?
                .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))?;
            let mut flags = row.flags;
            f(&mut flags);
            if flags != row.flags {
                let _ = format_sqlite_update_flags(&path, &[(id.to_string(), flags)])?;
                let change = [(id.to_string(), flags)];
                self.update_cached_meta_flags(folder, &change);
                self.update_cached_message_flags(folder, id, flags);
                let db_path = gloda::gloda_db_path(&self.root);
                if db_path.is_file() {
                    if let Ok(mut g) = gloda::Gloda::open(&db_path) {
                        let _ = g.update_folder_flags(self, folder, id, flags);
                    }
                }
            }
            return Ok(flags);
        }
        let rows = self.read_rows(folder)?;
        let mut rows = rows;
        let row = rows
            .iter_mut()
            .find(|r| r.key == id)
            .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))?;
        f(&mut row.flags);
        let flags = row.flags;
        self.write_rows(folder, &rows)?;
        self.update_cached_message_flags(folder, id, flags);
        let db_path = gloda::gloda_db_path(&self.root);
        if db_path.is_file() {
            if let Ok(mut g) = gloda::Gloda::open(&db_path) {
                let _ = g.update_folder_flags(self, folder, id, flags);
            }
        }
        Ok(flags)
    }

    pub fn set_flags(&self, folder: &str, id: &str, flags: Flags) -> StoreResult<()> {
        self.update_flags(folder, id, |f| *f = flags)?;
        Ok(())
    }

    /// Apply flag updates for many keys in one folder rewrite (non-Parquet)
    /// or one encrypted overlay batch (Parquet). Used by CONDSTORE sync so
    /// refreshing a large folder does not rewrite the whole file once per
    /// message.
    pub fn set_flags_many(&self, folder: &str, updates: &[(String, Flags)]) -> StoreResult<usize> {
        if updates.is_empty() {
            return Ok(0);
        }
        let (format, path) = {
            let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
            self.resolve_folder(folder)?
        };
        if matches!(
            format,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) && format == self.storage_format()
        {
            // Only the tiny key/flags columns are decoded; current overlay
            // values shadow base flags so repeated edits stay correct.
            let mut current = read_parquet_flags_map(&path)?;
            let (overlay, _) = self.flag_overlay_snapshot();
            if let Some(overrides) = overlay.get(folder) {
                for (key, flags) in overrides {
                    if let Some(slot) = current.get_mut(key) {
                        *slot = *flags;
                    }
                }
            }
            let mut changed: Vec<(String, Flags)> = Vec::new();
            for (id, flags) in updates {
                if let Some(slot) = current.get_mut(id) {
                    if *slot != *flags {
                        *slot = *flags;
                        changed.push((id.clone(), *flags));
                    }
                }
            }
            if changed.is_empty() {
                return Ok(0);
            }
            self.mutate_flag_overlay(folder, &changed, false)?;
            self.update_cached_meta_flags(folder, &changed);
            for (id, flags) in &changed {
                self.update_cached_message_flags(folder, id, *flags);
            }
            let db_path = gloda::gloda_db_path(&self.root);
            if db_path.is_file() {
                if let Ok(mut g) = gloda::Gloda::open(&db_path) {
                    for (id, flags) in &changed {
                        let _ = g.update_folder_flags(self, folder, id, *flags);
                    }
                }
            }
            return Ok(changed.len());
        }
        if format == StorageFormat::Mbox && format == self.storage_format() {
            let current = self.flags_by_key(folder)?;
            let mut changed: Vec<(String, Flags)> = Vec::new();
            for (id, flags) in updates {
                if current.get(id).is_some_and(|old| old != flags) {
                    changed.push((id.clone(), *flags));
                }
            }
            if changed.is_empty() {
                return Ok(0);
            }
            self.mutate_flag_overlay(folder, &changed, false)?;
            self.update_cached_meta_flags(folder, &changed);
            for (id, flags) in &changed {
                self.update_cached_message_flags(folder, id, *flags);
            }
            let db_path = gloda::gloda_db_path(&self.root);
            if db_path.is_file() {
                if let Ok(mut g) = gloda::Gloda::open(&db_path) {
                    for (id, flags) in &changed {
                        let _ = g.update_folder_flags(self, folder, id, *flags);
                    }
                }
            }
            return Ok(changed.len());
        }
        if format == StorageFormat::Sqlite {
            let _write_guard = self.io_lock.write().unwrap_or_else(|p| p.into_inner());
            let current: HashMap<String, Flags> = format_sqlite_flags(&path)?.into_iter().collect();
            let mut changed: Vec<(String, Flags)> = Vec::new();
            for (id, flags) in updates {
                if current.get(id).is_some_and(|old| old != flags) {
                    changed.push((id.clone(), *flags));
                }
            }
            if changed.is_empty() {
                return Ok(0);
            }
            let applied = format_sqlite_update_flags(&path, &changed)?;
            if applied > 0 {
                self.update_cached_meta_flags(folder, &changed);
                for (id, flags) in &changed {
                    self.update_cached_message_flags(folder, id, *flags);
                }
            }
            return Ok(applied);
        }
        let wanted: HashMap<&str, Flags> = updates.iter().map(|(k, f)| (k.as_str(), *f)).collect();
        let mut rows = self.read_rows(folder)?;
        let mut changed: Vec<(String, Flags)> = Vec::new();
        for row in &mut rows {
            if let Some(flags) = wanted.get(row.key.as_str()) {
                if row.flags != *flags {
                    row.flags = *flags;
                    changed.push((row.key.clone(), *flags));
                }
            }
        }
        if changed.is_empty() {
            return Ok(0);
        }
        self.write_rows(folder, &rows)?;
        for (id, flags) in &changed {
            self.update_cached_message_flags(folder, id, *flags);
        }
        let db_path = gloda::gloda_db_path(&self.root);
        if db_path.is_file() {
            if let Ok(mut g) = gloda::Gloda::open(&db_path) {
                for (id, flags) in &changed {
                    let _ = g.update_folder_flags(self, folder, id, *flags);
                }
            }
        }
        Ok(changed.len())
    }

    pub fn toggle_flags(&self, folder: &str, id: &str, mask: Flags) -> StoreResult<Flags> {
        self.update_flags(folder, id, |f| f.toggle(mask))
    }

    /// Move to another folder, preserving flags. The key stays the same.
    /// Records an outbound journal entry so the move is replayed on
    /// the server at the next IMAP sync (see `OutboundOp`).
    pub fn move_message(&self, from: &str, id: &str, to: &str) -> StoreResult<()> {
        if !self.folder_exists(to) {
            return Err(StoreError::NotFound(format!("folder {}", to)));
        }
        if !self.folder_exists(from) {
            return Err(StoreError::NotFound(format!("folder {}", from)));
        }
        if from == to {
            return Ok(());
        }
        let (from_fmt, from_path, to_fmt, to_path) = {
            let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
            let (ff, fp) = self.resolve_folder(from)?;
            let (tf, tp) = self.resolve_folder(to)?;
            (ff, fp, tf, tp)
        };
        let canonical = self.storage_format();
        let fast_delta = matches!(
            from_fmt,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) && matches!(
            to_fmt,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) && from_fmt == canonical
            && to_fmt == canonical;
        if fast_delta {
            let msg = if let Some(row) = self.delta_added_row(from, id) {
                row
            } else if self.delta_is_removed(from, id) {
                return Err(StoreError::NotFound(format!("message {} in {}", id, from)));
            } else {
                let mut row = self
                    .read_parquet_row_by_id(from, &from_path, id, true)?
                    .ok_or_else(|| {
                        StoreError::NotFound(format!("message {} in {}", id, from))
                    })?;
                if let Some(over) = self
                    .flag_overlay_snapshot()
                    .0
                    .get(from)
                    .and_then(|m| m.get(id))
                    .copied()
                {
                    row.flags = over;
                }
                row
            };
            let raw_for_gloda = msg.raw.clone();
            let flags = msg.flags;
            let date = msg.date;
            let key = id.to_string();
            self.mutate_delta(|map| {
                map.remove_key(from, &key);
                map.add_row(to, msg);
            })?;
            self.clear_folder_caches(from);
            self.clear_folder_caches(to);
            let db = gloda::gloda_db_path(&self.root);
            if db.is_file() {
                if let Ok(mut g) = gloda::Gloda::open(&db) {
                    let _ = g.remove_folder_message(from, &key);
                    let _ = g.insert_folder_message(self, to, &key, &raw_for_gloda, flags, date);
                }
            }
            self.record_op(OutboundOp::Move {
                key,
                from: from.to_string(),
                to: to.to_string(),
            });
            return Ok(());
        }
        let _ = to_path;
        let mut src_rows = self.read_rows(from)?;
        let pos = src_rows
            .iter()
            .position(|r| r.key == id)
            .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, from)))?;
        let msg = src_rows.remove(pos);
        let key = msg.key.clone();
        let mut dest_rows = self.read_rows(to)?;
        dest_rows.push(msg);
        // Write the destination first so a failure cannot lose the message.
        self.write_rows(to, &dest_rows)?;
        self.write_rows(from, &src_rows)?;
        self.record_op(OutboundOp::Move {
            key,
            from: from.to_string(),
            to: to.to_string(),
        });
        Ok(())
    }

    /// Classify a just-stored Inbox message with the junk filter.
    pub fn classify_new_message(
        &self,
        filter: &SpamFilter,
        whitelist: &AddressBook,
        folder: &str,
        id: &str,
    ) -> StoreResult<bool> {
        if special_folder(folder) != Some(SpecialFolder::Inbox) || !filter.is_trained() {
            return Ok(false);
        }
        let msg = self.read_message(folder, id)?;
        if sender_whitelisted(&msg, whitelist) || !filter.is_junk(&msg) {
            return Ok(false);
        }
        let junk = sibling_special_folder(folder, FOLDER_JUNK);
        if !self.folder_exists(&junk) {
            self.create_folder(&junk)?;
        }
        self.move_message(folder, id, &junk)?;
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

    /// Manual training marks (Thunderbird "Mark as Junk/Not Junk").
    pub fn mark_junk(&self, profile_dir: &Path, folder: &str, id: &str) -> StoreResult<(u32, u32)> {
        let msg = self.read_message(folder, id)?;
        let junk = sibling_special_folder(folder, FOLDER_JUNK);
        if !self.folder_exists(&junk) {
            self.create_folder(&junk)?;
        }
        self.move_message(folder, id, &junk)?;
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
        let inbox = sibling_special_folder(folder, FOLDER_INBOX);
        if !self.folder_exists(&inbox) {
            self.create_folder(&inbox)?;
        }
        self.move_message(folder, id, &inbox)?;
        let mut filter = SpamFilter::load(profile_dir);
        filter.train_ham(&msg);
        filter.save(profile_dir)?;
        Ok((filter.ham_msgs, filter.spam_msgs))
    }

    /// Thunderbird delete = move to Trash. Expunge = remove for good.
    pub fn delete_message(&self, folder: &str, id: &str) -> StoreResult<()> {
        if special_folder(folder) == Some(SpecialFolder::Trash) {
            self.expunge_message(folder, id)
        } else {
            let trash = sibling_special_folder(folder, FOLDER_TRASH);
            if !self.folder_exists(&trash) {
                self.create_folder(&trash)?;
            }
            self.move_message(folder, id, &trash)
        }
    }

    /// Delete many messages (move to Trash, or expunge from Trash) using one
    /// delta-overlay commit for Parquet folders instead of rewriting on each row.
    pub fn delete_messages(&self, items: &[(String, String)]) -> StoreResult<Vec<String>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let canonical = self.storage_format();
        let mut moves: Vec<(String, String, StoredMessage)> = Vec::new();
        let mut expunges: Vec<(String, String)> = Vec::new();
        let mut slow: Vec<(String, String)> = Vec::new();
        for (folder, id) in items {
            let (format, path) = {
                let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
                self.resolve_folder(folder)?
            };
            let is_trash = special_folder(folder) == Some(SpecialFolder::Trash);
            let fast = matches!(
                format,
                StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
            ) && format == canonical;
            if !fast {
                slow.push((folder.clone(), id.clone()));
                continue;
            }
            if is_trash {
                let existed = self.delta_added_row(folder, id).is_some()
                    || (!self.delta_is_removed(folder, id)
                        && self
                            .read_parquet_row_by_id(folder, &path, id, false)?
                            .is_some());
                if existed {
                    expunges.push((folder.clone(), id.clone()));
                }
                continue;
            }
            let mut row = if let Some(row) = self.delta_added_row(folder, id) {
                row
            } else if self.delta_is_removed(folder, id) {
                continue;
            } else {
                match self.read_parquet_row_by_id(folder, &path, id, true)? {
                    Some(row) => row,
                    None => continue,
                }
            };
            if let Some(over) = self
                .flag_overlay_snapshot()
                .0
                .get(folder)
                .and_then(|m| m.get(id))
                .copied()
            {
                row.flags = over;
            }
            let trash = sibling_special_folder(folder, FOLDER_TRASH);
            if !self.folder_exists(&trash) {
                let _ = self.create_folder(&trash);
            }
            moves.push((folder.clone(), trash, row));
        }
        let mut deleted: Vec<String> = Vec::new();
        if !moves.is_empty() || !expunges.is_empty() {
            let mut touched: HashSet<String> = HashSet::new();
            self.mutate_delta(|map| {
                for (folder, id) in &expunges {
                    map.remove_key(folder, id);
                }
                for (from, to, row) in &moves {
                    map.remove_key(from, &row.key);
                    map.add_row(
                        to,
                        StoredMessage {
                            key: row.key.clone(),
                            flags: row.flags,
                            date: row.date,
                            raw: row.raw.clone(),
                        },
                    );
                }
            })?;
            for (from, to, row) in &moves {
                touched.insert(from.clone());
                touched.insert(to.clone());
                deleted.push(row.key.clone());
            }
            for (folder, id) in &expunges {
                touched.insert(folder.clone());
                deleted.push(id.clone());
            }
            for folder in &touched {
                self.clear_folder_caches(folder);
            }
            let db = gloda::gloda_db_path(&self.root);
            if db.is_file() {
                if let Ok(mut g) = gloda::Gloda::open(&db) {
                    for (folder, id) in &expunges {
                        let _ = g.remove_folder_message(folder, id);
                    }
                    for (from, to, row) in &moves {
                        let _ = g.remove_folder_message(from, &row.key);
                        let _ = g.insert_folder_message(
                            self, to, &row.key, &row.raw, row.flags, row.date,
                        );
                    }
                }
            }
            for (_, id) in &expunges {
                if self.tag_map().contains_key(id) {
                    let _ = self.set_tags::<&str>(id, &[]);
                }
                self.record_op(OutboundOp::Delete { key: id.clone() });
            }
            for (from, to, row) in &moves {
                self.record_op(OutboundOp::Move {
                    key: row.key.clone(),
                    from: from.clone(),
                    to: to.clone(),
                });
            }
        }
        for (folder, id) in &slow {
            if self.delete_message(folder, id).is_ok() {
                deleted.push(id.clone());
            }
        }
        Ok(deleted)
    }

    /// Remove a message for good and journal the deletion.
    pub fn expunge_message(&self, folder: &str, id: &str) -> StoreResult<()> {
        self.expunge_inner(folder, id, true)
    }

    /// Unlink without journaling: for server-originated removals
    /// (CONDSTORE vanished), where the server already agrees.
    pub fn expunge_message_local(&self, folder: &str, id: &str) -> StoreResult<()> {
        self.expunge_inner(folder, id, false)
    }

    fn expunge_inner(&self, folder: &str, id: &str, record: bool) -> StoreResult<()> {
        let (format, path) = {
            let _guard = self.io_lock.read().unwrap_or_else(|p| p.into_inner());
            self.resolve_folder(folder)?
        };
        if matches!(
            format,
            StorageFormat::Parquet | StorageFormat::ParquetZeroDuck
        ) && format == self.storage_format()
        {
            let existed = if self.delta_added_row(folder, id).is_some() {
                true
            } else if self.delta_is_removed(folder, id) {
                false
            } else {
                self.read_parquet_row_by_id(folder, &path, id, false)?
                    .is_some()
            };
            if !existed {
                return Err(StoreError::NotFound(format!("message {} in {}", id, folder)));
            }
            let key = id.to_string();
            self.mutate_delta(|map| map.remove_key(folder, &key))?;
            self.clear_folder_caches(folder);
            let db = gloda::gloda_db_path(&self.root);
            if db.is_file() {
                if let Ok(mut g) = gloda::Gloda::open(&db) {
                    let _ = g.remove_folder_message(folder, &key);
                }
            }
            if self.tag_map().contains_key(&key) {
                let _ = self.set_tags::<&str>(&key, &[]);
            }
            if record {
                self.record_op(OutboundOp::Delete { key });
            }
            return Ok(());
        }
        let mut rows = self.read_rows(folder)?;
        let pos = rows
            .iter()
            .position(|r| r.key == id)
            .ok_or_else(|| StoreError::NotFound(format!("message {} in {}", id, folder)))?;
        let key = rows.remove(pos).key;
        self.write_rows(folder, &rows)?;
        if self.tag_map().contains_key(&key) {
            let _ = self.set_tags::<&str>(&key, &[]);
        }
        if record {
            self.record_op(OutboundOp::Delete { key });
        }
        Ok(())
    }

    /// Set flag bits (additive; never clears). Returns the resulting flags.
    pub fn add_flags(&self, folder: &str, id: &str, mask: Flags) -> StoreResult<Flags> {
        self.update_flags(folder, id, |f| f.insert(mask))
    }
}

// ---------------------------------------------------------------- mbox

/// Byte ranges of messages in mbox `data` (separator lines excluded).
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

/// Remove `>` quoting from mbox-escaped `>From ` lines.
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
        let mut rows = self.read_rows(folder)?;
        let mut n = 0usize;
        for r in split_mbox_ranges(data) {
            let raw = unescape_mbox_from(&data[r]);
            rows.push(StoredMessage {
                key: unique_name(),
                flags: Flags::SEEN,
                date: rustbird_mime::now_unix(),
                raw: raw.into_owned(),
            });
            n += 1;
        }
        if n > 0 {
            self.write_rows(folder, &rows)?;
        }
        Ok(n)
    }

    /// Stream an mbox export to `w` (oldest first).
    fn export_mbox_to<W: Write>(&self, folder: &str, w: &mut W) -> StoreResult<()> {
        let metas = self.list_messages(folder)?;
        let rows = self.read_rows(folder)?;
        let by_key: HashMap<String, &StoredMessage> =
            rows.iter().map(|r| (r.key.clone(), r)).collect();
        let mut ordered: Vec<&MessageMeta> = metas.iter().collect();
        ordered.sort_by_key(|m| m.effective_date());
        for meta in ordered {
            let raw = match by_key.get(&meta.id) {
                Some(r) => r.raw.as_slice(),
                None => continue,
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

/// Persisted `<server-uid> -> local key` map so IMAP/POP3 sync is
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
/// (see `condstore::execute_message_ops`).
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

/// A journaled op with its sequence number.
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
        let a = s
            .add_message("Inbox", &raw("alpha", "a@x.org"), Flags::SEEN)
            .unwrap();
        let b = s
            .add_message("Inbox", &raw("beta", "b@x.org"), Flags::SEEN)
            .unwrap();
        // Warm the listing cache, then change only tags.
        assert!(s
            .list_messages("Inbox")
            .unwrap()
            .iter()
            .all(|m| m.tags.is_empty()));
        assert_eq!(
            s.set_tags(&a, &["work", "$label1", "WORK", "bad tag"])
                .unwrap(),
            vec!["$label1", "work"]
        );
        let l = s.list_messages("Inbox").unwrap();
        assert_eq!(
            l.iter().find(|m| m.id == a).unwrap().tags,
            vec!["$label1", "work"]
        );
        // Another Store on the same root (CLI vs GUI) sees the change.
        let other = Store::new(&root);
        assert!(other.toggle_tag(&b, "todo").unwrap());
        assert_eq!(
            s.list_messages("Inbox")
                .unwrap()
                .iter()
                .find(|m| m.id == b)
                .unwrap()
                .tags,
            vec!["todo"]
        );
        assert!(!other.toggle_tag(&b, "TODO").unwrap());
        assert!(s.tags_of(&b).is_empty());
        // Search: tag terms, also combined with others.
        let q = SearchQuery::parse("tag:work alpha");
        assert_eq!(s.search_folder("Inbox", &q).unwrap().len(), 1);
        let q = SearchQuery::parse("tag:\"to do\"").resolve_tags(&TagSet::default());
        assert!(s.search_all(&q).unwrap().is_empty());
        // Tags follow a move (keys are stable) and appear on read.
        s.move_message("Inbox", &a, "Archive").unwrap();
        assert_eq!(
            s.read_message("Archive", &a).unwrap().tags,
            vec!["$label1", "work"]
        );
        assert_eq!(
            s.list_messages("Archive").unwrap()[0].tags,
            vec!["$label1", "work"]
        );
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
        let a = s
            .add_message(
                "Inbox",
                &raw("invoice 7", "billing@x.org"),
                Flags::default(),
            )
            .unwrap();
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
    fn parquet_lifecycle() {
        let root = temp_root("lifecycle");
        let s = Store::new(&root);
        s.init().unwrap();
        assert!(s.list_folders().unwrap().iter().any(|i| i == "Inbox"));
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
        let m = s.read_message("Inbox", &k2).unwrap();
        assert_eq!(m.flags, Flags::SEEN | Flags::FLAGGED);
        assert_eq!(m.subject, "second note");
        let hits = s
            .search_folder("Inbox", &SearchQuery::parse("Body of second"))
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, k2);
        assert_eq!(s.resolve_id("Inbox", &k1[..k1.len() - 2]).unwrap(), k1);
        s.toggle_flags("Inbox", &k1, Flags::SEEN).unwrap();
        assert_eq!(s.read_message("Inbox", &k1).unwrap().flags, Flags::SEEN);
        s.move_message("Inbox", &k1, "Archive").unwrap();
        assert_eq!(s.list_messages("Archive").unwrap().len(), 1);
        s.delete_message("Archive", &k1).unwrap();
        assert_eq!(s.list_messages("Trash").unwrap().len(), 1);
        s.delete_message("Trash", &k1).unwrap();
        assert_eq!(s.list_messages("Trash").unwrap().len(), 0);
        s.create_folder("Projects/2026").unwrap();
        assert!(s.folder_exists("Projects/2026"));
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
        assert_eq!(s.list_messages_page("Inbox", 1, 1, false).unwrap().len(), 1);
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

        let key = hits[0].id.clone();
        s.move_message("Inbox", &key, "Archive").unwrap();
        let hits = s.search_all(&q).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(&*hits[0].folder, "Archive");

        s.expunge_message("Archive", &key).unwrap();
        assert!(s.search_all(&q).unwrap().is_empty());

        s.add_message(
            "Inbox",
            &raw("casino again", "spam@promo.example"),
            Flags::default(),
        )
        .unwrap();
        assert_eq!(s.search_all(&q).unwrap().len(), 1);

        let unread = s.search_all(&SearchQuery::parse("is:unread")).unwrap();
        assert_eq!(unread.len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn indexed_search_covers_all_accounts_and_flag_updates() {
        let root = temp_root("gloda-indexed");
        let s = Store::new(&root);
        s.init().unwrap();
        s.create_folder("acct1/Inbox").unwrap();
        s.create_folder("acct2/Inbox").unwrap();
        let k1 = s
            .add_message(
                "acct1/Inbox",
                &raw("project alpha launch", "alice@example.com"),
                Flags::default(),
            )
            .unwrap();
        let k2 = s
            .add_message(
                "acct2/Inbox",
                b"From: bob@example.com\r\nTo: me@example.com\r\nSubject: status\r\n\r\nbody mentions alpha in content\r\n",
                Flags::default(),
            )
            .unwrap();
        s.reconcile_gloda().unwrap();
        let cancel = AtomicBool::new(false);
        let (hits, _) = s
            .search_all_cancellable(&SearchQuery::parse("alpha"), 100, &cancel)
            .unwrap();
        assert_eq!(hits.len(), 2, "{hits:?}");
        let folders: HashSet<&str> = hits.iter().map(|m| &*m.folder).collect();
        assert!(folders.contains("acct1/Inbox"));
        assert!(folders.contains("acct2/Inbox"));

        let (from_hits, _) = s
            .search_all_cancellable(&SearchQuery::parse("from:alice"), 100, &cancel)
            .unwrap();
        assert_eq!(from_hits.len(), 1);
        assert_eq!(from_hits[0].id, k1);

        s.toggle_flags("acct1/Inbox", &k1, Flags::SEEN).unwrap();
        let (read_hits, _) = s
            .search_all_cancellable(&SearchQuery::parse("alpha is:read"), 100, &cancel)
            .unwrap();
        assert_eq!(read_hits.len(), 1);
        assert_eq!(read_hits[0].id, k1);
        let (unread_hits, _) = s
            .search_all_cancellable(&SearchQuery::parse("alpha is:unread"), 100, &cancel)
            .unwrap();
        assert_eq!(unread_hits.len(), 1);
        assert_eq!(unread_hits[0].id, k2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_maildir_migrates_to_parquet_with_backup() {
        let root = temp_root("migrate");
        let sent = root.join(".Sent").join("cur");
        std::fs::create_dir_all(&sent).unwrap();
        std::fs::create_dir_all(root.join(".Sent").join("new")).unwrap();
        std::fs::create_dir_all(root.join(".Sent").join("tmp")).unwrap();
        std::fs::write(
            sent.join("123.1_q0.rustbird;2,S"),
            raw("legacy one", "alice@example.com"),
        )
        .unwrap();
        let s = Store::new(&root);
        s.init().unwrap();
        assert!(root.join(".Sent.parquet").is_file());
        assert!(root.join(".Sent.maildir-backup").is_dir());
        let list = s.list_messages("Sent").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "123.1_q0.rustbird");
        assert_eq!(list[0].subject, "legacy one");
        assert!(list[0].flags.contains(Flags::SEEN));
        assert_eq!(
            s.read_raw("Sent", "123.1_q0.rustbird").unwrap(),
            raw("legacy one", "alice@example.com")
        );
        // A second init sees the Parquet file and does not duplicate.
        s.init().unwrap();
        assert_eq!(s.list_messages("Sent").unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn store_key_file_is_versioned_envelope_and_stable() {
        let root = temp_root("keygen");
        let s = Store::new(&root);
        let text = std::fs::read_to_string(s.key_path()).unwrap();
        assert!(
            text.starts_with("v2 "),
            "key file must use envelope format: {text}"
        );
        let (master, dek) = secure::decode_key_file(text.as_bytes()).unwrap();
        assert_ne!(master, dek, "master and data keys must be independent");
        assert!(master.iter().any(|b| *b != master[0]));
        assert!(dek.iter().any(|b| *b != dek[0]));
        let (master2, dek2) =
            secure::decode_key_file(&std::fs::read(s.key_path()).unwrap()).unwrap();
        assert_eq!(master, master2);
        assert_eq!(dek, dek2);
        let s2 = Store::new(&root);
        let (m3, d3) = secure::decode_key_file(&std::fs::read(s2.key_path()).unwrap()).unwrap();
        assert_eq!(master, m3);
        assert_eq!(dek, d3);
        let exported = s.export_recovery_key();
        let (em, ed) = secure::decode_key_file(exported.as_bytes()).unwrap();
        assert_eq!((em, ed), (master, dek));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_single_key_file_upgrades_to_envelope_with_same_data_key() {
        let root = temp_root("legacy-key");
        std::fs::create_dir_all(&root).unwrap();
        let legacy = [0x5au8; 32];
        std::fs::write(root.join(STORE_KEY_FILE), hex_encode(&legacy)).unwrap();
        let s = Store::new(&root);
        let text = std::fs::read_to_string(s.key_path()).unwrap();
        assert!(text.starts_with("v2 "));
        let (master, dek) = secure::decode_key_file(text.as_bytes()).unwrap();
        assert_eq!(dek, legacy);
        assert_eq!(master, legacy);
        s.init().unwrap();
        let raw_msg = raw("legacy key mail", "alice@example.com");
        let k = s.add_message("Inbox", &raw_msg, Flags::SEEN).unwrap();
        let s2 = Store::new(&root);
        assert_eq!(s2.read_raw("Inbox", &k).unwrap(), raw_msg);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rotate_key_rewraps_data_key_without_rewriting_folders() {
        let root = temp_root("rotate-envelope");
        let s = Store::new(&root);
        s.init().unwrap();
        let mut expected: Vec<(String, String, Vec<u8>)> = Vec::new();
        let cases: [(StorageFormat, &str, &str); 6] = [
            (StorageFormat::Parquet, "Inbox", "parquet secret"),
            (StorageFormat::Folder, "Files", "files secret"),
            (StorageFormat::Mbox, "Mbox", "mbox secret"),
            (StorageFormat::Sqlite, "Sqlite", "sqlite secret"),
            (StorageFormat::ParquetZeroDuck, "ZeroDuck", "zeroduck secret"),
            (StorageFormat::Cas, "Cas", "cas secret"),
        ];
        for (format, folder, subject) in cases {
            s.set_storage_format(format);
            if !s.folder_exists(folder) {
                s.create_folder(folder).unwrap();
            }
            let raw_msg = raw(subject, "alice@example.com");
            let key = s.add_message(folder, &raw_msg, Flags::SEEN).unwrap();
            expected.push((folder.to_string(), key, raw_msg));
        }
        let old_text = std::fs::read(s.key_path()).unwrap();
        let (old_master, old_dek) = secure::decode_key_file(&old_text).unwrap();
        let dir_bytes = |p: PathBuf| -> Vec<u8> {
            if p.is_dir() {
                let mut names: Vec<_> = std::fs::read_dir(&p)
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .map(|e| std::fs::read(e.path()).unwrap())
                    .collect();
                names.sort();
                names.concat()
            } else {
                std::fs::read(p).unwrap_or_default()
            }
        };
        let names = [
            "Inbox.parquet",
            ".Files.maildir",
            ".Mbox.mbox",
            ".Sqlite.sqlite",
            ".ZeroDuck.parquet",
            ".Cas.cas",
        ];
        let before: Vec<Vec<u8>> = names.iter().map(|n| dir_bytes(root.join(n))).collect();
        let result = s.rotate_key().unwrap();
        assert!(result.envelope_only);
        assert!(result.folders >= 6, "{result:?}");
        assert!(result.duration_ms < 1000, "envelope rotation must be fast");
        let new_text = std::fs::read(s.key_path()).unwrap();
        let (new_master, new_dek) = secure::decode_key_file(&new_text).unwrap();
        assert_ne!(old_master, new_master, "master key must roll");
        assert_eq!(old_dek, new_dek, "data key must be preserved");
        let after: Vec<Vec<u8>> = names.iter().map(|n| dir_bytes(root.join(n))).collect();
        for (i, (a, b)) in before.iter().zip(after.iter()).enumerate() {
            assert_eq!(
                a, b,
                "folder {i} must not be rewritten during envelope rotation"
            );
        }
        let s2 = Store::new(&root);
        for (folder, key, raw_msg) in &expected {
            assert_eq!(&s2.read_raw(folder, key).unwrap(), raw_msg, "{folder}");
        }
        let meta = s2.last_rotation().unwrap();
        assert_eq!(meta.kind, "envelope");
        assert_eq!(meta.mode, "AES-256-GCM");
        assert!(meta.last_rotated > 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rotate_key_rewrite_reencrypts_every_folder_and_format() {
        let root = temp_root("rotate-rewrite");
        let s = Store::new(&root);
        s.init().unwrap();
        let mut expected: Vec<(String, String, Vec<u8>)> = Vec::new();
        let cases: [(StorageFormat, &str, &str); 6] = [
            (StorageFormat::Parquet, "Inbox", "parquet secret"),
            (StorageFormat::Folder, "Files", "files secret"),
            (StorageFormat::Mbox, "Mbox", "mbox secret"),
            (StorageFormat::Sqlite, "Sqlite", "sqlite secret"),
            (StorageFormat::ParquetZeroDuck, "ZeroDuck", "zeroduck secret"),
            (StorageFormat::Cas, "Cas", "cas secret"),
        ];
        for (format, folder, subject) in cases {
            s.set_storage_format(format);
            if !s.folder_exists(folder) {
                s.create_folder(folder).unwrap();
            }
            let raw_msg = raw(subject, "alice@example.com");
            let key = s.add_message(folder, &raw_msg, Flags::SEEN).unwrap();
            expected.push((folder.to_string(), key, raw_msg));
        }
        s.set_storage_format(StorageFormat::Parquet);
        let old_key_file = std::fs::read(s.key_path()).unwrap();
        let (old_master, old_dek) = secure::decode_key_file(&old_key_file).unwrap();
        let names = [
            "Inbox.parquet",
            ".Files.maildir",
            ".Mbox.mbox",
            ".Sqlite.sqlite",
            ".ZeroDuck.parquet",
            ".Cas.cas",
        ];
        let dir_bytes = |p: PathBuf| -> Vec<u8> {
            if p.is_dir() {
                let mut names: Vec<_> = std::fs::read_dir(&p)
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .map(|e| std::fs::read(e.path()).unwrap())
                    .collect();
                names.sort();
                names.concat()
            } else {
                std::fs::read(p).unwrap_or_default()
            }
        };
        let old_files: Vec<Vec<u8>> = names.iter().map(|n| dir_bytes(root.join(n))).collect();
        let progress = Arc::new(KeyRotationProgress::default());
        let result = s
            .rotate_key_with_progress(true, Some(progress.clone()))
            .unwrap();
        assert!(!result.envelope_only);
        assert!(result.folders >= 6, "{result:?}");
        assert_eq!(result.messages, 6);
        assert!(result.bytes > 0);
        let snap = progress.snapshot();
        assert!(snap.finished && snap.error.is_none());
        assert_eq!(snap.done_folders, snap.total_folders);
        let new_key_file = std::fs::read(s.key_path()).unwrap();
        let (new_master, new_dek) = secure::decode_key_file(&new_key_file).unwrap();
        assert_ne!(old_master, new_master);
        assert_ne!(old_dek, new_dek);
        for (folder, key, raw_msg) in &expected {
            assert_eq!(&s.read_raw(folder, key).unwrap(), raw_msg, "{folder}");
        }
        let new_files: Vec<Vec<u8>> = names.iter().map(|n| dir_bytes(root.join(n))).collect();
        for (i, (old, new)) in old_files.iter().zip(new_files.iter()).enumerate() {
            assert_ne!(old, new, "folder {i} was not re-encrypted");
        }
        let s2 = Store::new(&root);
        for (folder, key, raw_msg) in &expected {
            assert_eq!(&s2.read_raw(folder, key).unwrap(), raw_msg, "{folder}");
        }
        assert!(!root.join(ROTATION_MARKER_FILE).exists());
        let leftovers: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(ROTATION_BACKUP_TAG))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let meta = s2.last_rotation().unwrap();
        assert_eq!(meta.kind, "rewrite");
        assert_eq!(meta.messages, 6);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn interrupted_rotation_rolls_back_or_finishes() {
        // Crashed before the key swap: backups are restored.
        let root = temp_root("rotation-rollback");
        let s = Store::new(&root);
        s.init().unwrap();
        let msg = raw("rollback mail", "alice@example.com");
        let k = s.add_message("Inbox", &msg, Flags::SEEN).unwrap();
        let live = root.join("Inbox.parquet");
        let backup = root.join(format!("Inbox.parquet{}{}", ROTATION_BACKUP_TAG, "123"));
        std::fs::copy(&live, &backup).unwrap();
        std::fs::write(&live, b"broken").unwrap();
        let other_master = generate_store_key().unwrap();
        let other_dek = generate_store_key().unwrap();
        std::fs::write(
            root.join(ROTATION_MARKER_FILE),
            secure::encode_key_file(&other_master, &other_dek),
        )
        .unwrap();
        let s2 = Store::new(&root);
        assert_eq!(s2.read_raw("Inbox", &k).unwrap(), msg);
        assert!(!backup.exists());
        assert!(!root.join(ROTATION_MARKER_FILE).exists());

        // Crashed after the key swap: backups are discarded.
        let backup2 = root.join(format!("Inbox.parquet{}{}", ROTATION_BACKUP_TAG, "456"));
        std::fs::write(&backup2, b"old copy").unwrap();
        std::fs::write(
            root.join(ROTATION_MARKER_FILE),
            std::fs::read(s2.key_path()).unwrap(),
        )
        .unwrap();
        let s3 = Store::new(&root);
        assert_eq!(s3.read_raw("Inbox", &k).unwrap(), msg);
        assert!(!backup2.exists());
        assert!(!root.join(ROTATION_MARKER_FILE).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn concurrent_reads_while_rewriting_stay_consistent() {
        let root = temp_root("rotation-concurrent");
        let s = Store::new(&root);
        s.init().unwrap();
        let mut keys = Vec::new();
        for i in 0..30 {
            let msg = raw(&format!("concurrent {i}"), "alice@example.com");
            keys.push((s.add_message("Inbox", &msg, Flags::SEEN).unwrap(), msg));
        }
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let store = s.clone();
                let keys = keys.clone();
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        let list = store.list_messages("Inbox").unwrap();
                        assert_eq!(list.len(), 30);
                        for (k, msg) in &keys {
                            assert_eq!(&store.read_raw("Inbox", k).unwrap(), msg);
                        }
                    }
                })
            })
            .collect();
        let rot = s.rotate_key_rewrite().unwrap();
        assert_eq!(rot.messages, 30);
        for r in readers {
            r.join().unwrap();
        }
        let fresh = Store::new(&root);
        for (k, msg) in &keys {
            assert_eq!(&fresh.read_raw("Inbox", k).unwrap(), msg);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stored_mail_is_encrypted_and_legacy_plaintext_still_reads() {
        let root = temp_root("encrypted");
        let s = Store::new(&root);
        s.init().unwrap();
        assert!(s.key_path().is_file(), "first-launch key file created");
        let secret = raw("top secret subject", "alice@example.com");
        let k = s.add_message("Inbox", &secret, Flags::default()).unwrap();
        assert_eq!(s.read_raw("Inbox", &k).unwrap(), secret);
        let file = std::fs::File::open(root.join("Inbox.parquet")).unwrap();
        let reader = SerializedFileReader::new(file).unwrap();
        let iter = reader.get_row_iter(None).unwrap();
        let mut saw_encrypted = false;
        for row in iter {
            let row = row.unwrap();
            for (name, field) in row.get_column_iter() {
                if name == "raw" {
                    if let Field::Bytes(b) = field {
                        let bytes = b.data();
                        assert!(bytes.starts_with(RAW_MAGIC), "row raw is not encrypted");
                        assert!(
                            !bytes.windows(18).any(|w| w == b"top secret subject"),
                            "plaintext leaked into Parquet"
                        );
                        saw_encrypted = true;
                    }
                }
            }
        }
        assert!(saw_encrypted);
        let legacy_root = temp_root("legacy-plain");
        let s2 = Store::new(&legacy_root);
        s2.init().unwrap();
        let plain = raw("legacy plain body", "bob@example.com");
        write_parquet(
            &legacy_root.join("Inbox.parquet"),
            &[StoredMessage {
                key: "legacy-key".into(),
                flags: Flags::default(),
                date: 1,
                raw: plain.clone(),
            }],
            None,
            false,
        )
        .unwrap();
        assert_eq!(s2.read_raw("Inbox", "legacy-key").unwrap(), plain);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&legacy_root);
    }

    #[test]
    fn storage_encryption_toggle_writes_plaintext_and_reads_both() {
        let root = temp_root("encrypt-toggle");
        let s = Store::new(&root);
        s.init().unwrap();
        s.set_encryption(false);
        assert!(!s.encryption_enabled());
        let plain = raw("toggle plain body", "alice@example.com");
        let k1 = s.add_message("Inbox", &plain, Flags::default()).unwrap();
        assert_eq!(s.read_raw("Inbox", &k1).unwrap(), plain);
        {
            let file = std::fs::File::open(root.join("Inbox.parquet")).unwrap();
            let reader = SerializedFileReader::new(file).unwrap();
            let mut saw_plain = false;
            for row in reader.get_row_iter(None).unwrap() {
                for (name, field) in row.unwrap().get_column_iter() {
                    if name == "raw" {
                        if let Field::Bytes(b) = field {
                            assert!(!b.data().starts_with(RAW_MAGIC));
                            saw_plain = true;
                        }
                    }
                }
            }
            assert!(saw_plain);
        }
        s.set_encryption(true);
        let secret = raw("toggle encrypted body", "bob@example.com");
        let k2 = s.add_message("Inbox", &secret, Flags::default()).unwrap();
        assert_eq!(s.read_raw("Inbox", &k1).unwrap(), plain);
        assert_eq!(s.read_raw("Inbox", &k2).unwrap(), secret);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn storage_aes128_and_mode_switching_keep_all_rows_readable() {
        let root = temp_root("encrypt-modes");
        let s = Store::new(&root);
        s.init().unwrap();

        s.set_encryption_mode(EncryptionMode::Aes128Gcm);
        let m128 = raw("aes128 body", "alice@example.com");
        let k128 = s.add_message("Inbox", &m128, Flags::default()).unwrap();
        {
            let file = std::fs::File::open(root.join("Inbox.parquet")).unwrap();
            let reader = SerializedFileReader::new(file).unwrap();
            let mut saw128 = false;
            for row in reader.get_row_iter(None).unwrap() {
                for (name, field) in row.unwrap().get_column_iter() {
                    if name == "raw" {
                        if let Field::Bytes(b) = field {
                            assert!(b.data().starts_with(RAW_MAGIC_AES128));
                            saw128 = true;
                        }
                    }
                }
            }
            assert!(saw128);
        }

        s.set_encryption_mode(EncryptionMode::None);
        let plain = raw("plain body", "bob@example.com");
        let kplain = s.add_message("Inbox", &plain, Flags::default()).unwrap();
        s.set_encryption_mode(EncryptionMode::Aes256Gcm);
        let m256 = raw("aes256 body", "carol@example.com");
        let k256 = s.add_message("Inbox", &m256, Flags::default()).unwrap();

        assert_eq!(s.encryption_mode(), EncryptionMode::Aes256Gcm);
        assert_eq!(s.read_raw("Inbox", &k128).unwrap(), m128);
        assert_eq!(s.read_raw("Inbox", &kplain).unwrap(), plain);
        assert_eq!(s.read_raw("Inbox", &k256).unwrap(), m256);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn thunderbird_identity_suffix_folders_map_to_specials() {
        let seg = |s: &str| vec![s.to_string()];
        let mut prefixes = HashMap::new();
        prefixes.insert(
            "alice@example.com".to_string(),
            "imap_gmail_com".to_string(),
        );
        prefixes.insert(
            "bob@example.org".to_string(),
            "outlook_office365_com".to_string(),
        );
        assert_eq!(
            thunderbird_folder_name(
                "Local Folders",
                true,
                &seg("Drafts-alice@example.com"),
                &prefixes
            ),
            "imap_gmail_com/Drafts"
        );
        assert_eq!(
            thunderbird_folder_name(
                "Local Folders",
                true,
                &seg("Sent-bob@example.org"),
                &prefixes
            ),
            "outlook_office365_com/Sent"
        );
        assert_eq!(
            thunderbird_folder_name(
                "Local Folders",
                true,
                &seg("Correio enviado-alice@example.com"),
                &prefixes
            ),
            "imap_gmail_com/Sent"
        );
        assert_eq!(
            thunderbird_folder_name(
                "imap.gmail.com",
                false,
                &["[Gmail]".to_string(), "Sent Mail".to_string()],
                &prefixes
            ),
            "imap_gmail_com/Sent"
        );
        assert_eq!(
            thunderbird_folder_name("imap.example.com", false, &seg("Sent-1"), &prefixes),
            "imap_example_com/Sent"
        );
        assert_eq!(
            thunderbird_folder_name("Local Folders", true, &seg("2023"), &prefixes),
            "local_folders/2023"
        );
        assert_eq!(
            thunderbird_folder_name("Local Folders", true, &seg("Drafts"), &prefixes),
            "local_folders/Drafts"
        );
    }

    #[test]
    fn thunderbird_remaps_existing_identity_suffix_folders() {
        let root = temp_root("tb-remap");
        let s = Store::new(&root);
        s.init().unwrap();
        s.create_folder("Drafts-alice_example_com").unwrap();
        s.add_message(
            "Drafts-alice_example_com",
            &raw("old identity draft", "a@x.example"),
            Flags::default(),
        )
        .unwrap();
        s.add_message(
            "Drafts",
            &raw("existing draft", "b@x.example"),
            Flags::default(),
        )
        .unwrap();
        let tb = temp_root("tb-remap-source");
        let profile = tb.join("Profiles").join("abc.default");
        let local = profile.join("Mail").join("Local Folders");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(
            profile.join("prefs.js"),
            b"user_pref(\"mail.server.server1.type\", \"imap\");\nuser_pref(\"mail.server.server1.directory-rel\", \"[ProfD]ImapMail/imap.gmail.com\");\nuser_pref(\"mail.server.server1.userName\", \"alice@example.com\");\n",
        )
        .unwrap();
        let src = local.join("Drafts-alice@example.com");
        let mbox = b"From old@example.com Fri Nov 21 15:55:06 1997\r\nFrom: old@example.com\r\nSubject: old\r\n\r\nbody\r\n";
        std::fs::write(&src, mbox).unwrap();
        let key = src.to_string_lossy().into_owned();
        let state = serde_json::json!({
            "files": {
                &key: { "offset": mbox.len(), "folder": "Drafts-alice_example_com" }
            }
        });
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join(THUNDERBIRD_STATE_FILE),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
        s.migrate_thunderbird_from_roots(std::slice::from_ref(&profile))
            .unwrap();
        assert!(!s.folder_exists("Drafts-alice_example_com"));
        assert_eq!(s.list_messages("imap_gmail_com/Drafts").unwrap().len(), 1);
        // Unrelated legacy folders are left alone.
        assert_eq!(s.list_messages("Drafts").unwrap().len(), 1);
        let saved: ThunderbirdState =
            serde_json::from_slice(&std::fs::read(root.join(THUNDERBIRD_STATE_FILE)).unwrap())
                .unwrap();
        assert_eq!(saved.files[&key].folder, "imap_gmail_com/Drafts");
        assert_eq!(saved.files[&key].offset, mbox.len() as u64);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&tb);
    }

    #[test]
    fn thunderbird_mbox_migration_is_incremental() {
        let root = temp_root("tb-target");
        let s = Store::new(&root);
        s.init().unwrap();
        let tb = temp_root("tb-source");
        let profile = tb.join("Profiles").join("abc.default");
        let local_inbox = profile.join("Mail").join("Local Folders").join("Inbox");
        std::fs::create_dir_all(local_inbox.parent().unwrap()).unwrap();
        let mbox = b"From alice@example.com Fri Nov 21 15:55:06 1997\r\nFrom: alice@example.com\r\nSubject: tb one\r\n\r\nhello\r\n\r\nFrom bob@example.com Fri Nov 21 15:55:06 1997\r\nFrom: bob@example.com\r\nSubject: tb two\r\n\r\nworld\r\n";
        std::fs::write(&local_inbox, mbox).unwrap();
        let local_2023 = profile.join("Mail").join("Local Folders").join("2023");
        std::fs::write(
            &local_2023,
            b"From carol@example.com Fri Nov 21 15:55:06 1997\r\nFrom: carol@example.com\r\nSubject: year\r\n\r\nbody\r\n",
        )
        .unwrap();
        // Thunderbird summary file must be skipped.
        std::fs::write(
            profile.join("Mail").join("Local Folders").join("Inbox.msf"),
            b"junk",
        )
        .unwrap();
        let imap_dir = profile.join("ImapMail").join("imap.example.com");
        std::fs::create_dir_all(&imap_dir).unwrap();
        std::fs::write(
            imap_dir.join("Inbox"),
            b"From dan@example.com Fri Nov 21 15:55:06 1997\r\nFrom: dan@example.com\r\nSubject: imap inbox\r\n\r\nbody\r\n",
        )
        .unwrap();
        let r = s
            .migrate_thunderbird_from_roots(std::slice::from_ref(&profile))
            .unwrap();
        assert_eq!(r.profiles, 1);
        assert_eq!(r.messages, 4, "{r:?}");
        assert!(s.folder_exists("local_folders/2023"));
        assert_eq!(s.list_messages("local_folders/Inbox").unwrap().len(), 2);
        assert_eq!(s.list_messages("imap_example_com/Inbox").unwrap().len(), 1);
        // Calling again does not duplicate.
        let r2 = s
            .migrate_thunderbird_from_roots(std::slice::from_ref(&profile))
            .unwrap();
        assert_eq!(r2.messages, 0);
        // Appending to an mbox imports only the new message.
        let mut appended = mbox.to_vec();
        appended.extend_from_slice(b"\r\nFrom erin@example.com Fri Nov 21 15:55:06 1997\r\nFrom: erin@example.com\r\nSubject: tb three\r\n\r\nnew\r\n");
        std::fs::write(&local_inbox, appended).unwrap();
        let r3 = s
            .migrate_thunderbird_from_roots(std::slice::from_ref(&profile))
            .unwrap();
        assert_eq!(r3.messages, 1);
        assert_eq!(s.list_messages("local_folders/Inbox").unwrap().len(), 3);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&tb);
    }

    #[test]
    fn nested_folders_create_list_move_and_collisions() {
        let root = temp_root("nested");
        let s = Store::new(&root);
        s.init().unwrap();
        for f in ["A", "A/B", "A/B/C", "X/C"] {
            s.create_folder(f).unwrap();
        }
        assert!(root.join(".A.B.C.parquet").is_file());
        assert!(root.join(".X.C.parquet").is_file());
        let folders = s.list_folders().unwrap();
        for expect in ["A", "A/B", "A/B/C", "X/C"] {
            assert!(
                folders.iter().any(|f| f == expect),
                "{expect} in {folders:?}"
            );
        }
        let k1 = s
            .add_message("A/B/C", &raw("deep one", "a@x.example"), Flags::default())
            .unwrap();
        s.add_message("X/C", &raw("other c", "b@x.example"), Flags::default())
            .unwrap();
        assert_eq!(s.list_messages("A/B/C").unwrap().len(), 1);
        assert_eq!(s.list_messages("X/C").unwrap().len(), 1);
        assert_eq!(s.list_messages("X/C").unwrap()[0].subject, "other c");
        s.move_message("A/B/C", &k1, "X/C").unwrap();
        assert_eq!(s.list_messages("A/B/C").unwrap().len(), 0);
        assert_eq!(s.list_messages("X/C").unwrap().len(), 2);
        for bad in ["", "A//B", "A/../B", "/A", "A/", "A\\B"] {
            assert!(s.create_folder(bad).is_err(), "{bad:?} must be rejected");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn folder_and_mbox_formats_roundtrip_and_convert_lazily() {
        let root = temp_root("formats");
        let s = Store::new(&root);
        s.init().unwrap();
        let first = raw("parquet body", "alice@example.com");
        let k1 = s.add_message("Inbox", &first, Flags::default()).unwrap();

        // Switching does not lose existing Parquet rows; the next write
        // converts the folder to the selected format.
        s.set_storage_format(StorageFormat::Folder);
        assert_eq!(s.list_messages("Inbox").unwrap().len(), 1);
        assert_eq!(s.read_raw("Inbox", &k1).unwrap(), first);
        s.toggle_flags("Inbox", &k1, Flags::SEEN).unwrap();
        assert!(!root.join("Inbox.parquet").exists());
        assert!(root.join("Inbox.maildir").is_dir());
        assert_eq!(s.list_messages("Inbox").unwrap().len(), 1);
        assert!(s.list_messages("Inbox").unwrap()[0]
            .flags
            .contains(Flags::SEEN));
        assert_eq!(s.read_raw("Inbox", &k1).unwrap(), first);

        let second = raw("folder body", "bob@example.com");
        let k2 = s.add_message("Inbox", &second, Flags::FLAGGED).unwrap();
        assert_eq!(s.list_messages("Inbox").unwrap().len(), 2);
        assert_eq!(s.read_raw("Inbox", &k2).unwrap(), second);

        s.set_storage_format(StorageFormat::Mbox);
        assert_eq!(s.list_messages("Inbox").unwrap().len(), 2);
        s.add_message(
            "Inbox",
            &raw("mbox body", "carol@example.com"),
            Flags::DRAFT,
        )
        .unwrap();
        assert!(!root.join("Inbox.maildir").exists());
        assert!(root.join("Inbox.mbox").is_file());
        assert_eq!(s.list_messages("Inbox").unwrap().len(), 3);
        assert_eq!(s.read_raw("Inbox", &k2).unwrap(), second);
        assert!(s
            .list_messages("Inbox")
            .unwrap()
            .iter()
            .any(|m| m.flags.contains(Flags::DRAFT)));
        s.create_folder("Projects/2026").unwrap();
        assert!(s
            .list_folders()
            .unwrap()
            .iter()
            .any(|i| i == "Projects/2026"));
        assert!(root.join(".Projects.2026.mbox").is_file());

        // Mbox rows are encrypted at rest when encryption is enabled, and
        // remain readable after switching encryption modes.
        s.set_encryption_mode(EncryptionMode::Aes128Gcm);
        let secret = raw("secret mbox body", "dave@example.com");
        let ks = s.add_message("Sent", &secret, Flags::default());
        // Sent exists from init() in mbox format only after the switch;
        // create it in the current format if it was still Parquet.
        let ks = match ks {
            Ok(k) => k,
            Err(_) => {
                s.create_folder("Sent").unwrap();
                s.add_message("Sent", &secret, Flags::default()).unwrap()
            }
        };
        assert_eq!(s.read_raw("Sent", &ks).unwrap(), secret);
        assert!(!std::fs::read(root.join(".Sent.mbox"))
            .unwrap()
            .windows(12)
            .any(|w| w == b"secret mbox "));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn choosing_a_storage_format_replaces_every_other_database_immediately() {
        let root = temp_root("atomic-format");
        let s = Store::new(&root);
        s.init().unwrap();
        let first = raw("first atomic", "alice@example.com");
        let second = raw("second atomic", "bob@example.com");
        let third = raw("third atomic", "carol@example.com");
        let k1 = s.add_message("Inbox", &first, Flags::SEEN).unwrap();
        let k2 = s.add_message("Inbox", &second, Flags::FLAGGED).unwrap();
        s.create_folder("Projects/2026").unwrap();
        let k3 = s
            .add_message("Projects/2026", &third, Flags::DRAFT)
            .unwrap();

        for format in [
            StorageFormat::Parquet,
            StorageFormat::Folder,
            StorageFormat::Mbox,
            StorageFormat::Sqlite,
            StorageFormat::Cas,
            StorageFormat::ParquetZeroDuck,
            StorageFormat::Parquet,
        ] {
            let conv = s.convert_storage_format(format).unwrap();
            assert!(conv.folders >= 3, "{format:?}: {conv:?}");
            assert!(conv.messages >= 3, "{format:?}: {conv:?}");
            assert_eq!(s.storage_format(), format);
            assert_eq!(s.list_messages("Inbox").unwrap().len(), 2);
            assert_eq!(s.read_raw("Inbox", &k1).unwrap(), first);
            assert_eq!(s.read_raw("Inbox", &k2).unwrap(), second);
            assert!(s
                .list_messages("Inbox")
                .unwrap()
                .iter()
                .any(|m| m.id == k2 && m.flags.contains(Flags::FLAGGED)));
            assert_eq!(s.read_raw("Projects/2026", &k3).unwrap(), third);
            for folder in ["Inbox", "Projects/2026", "Sent"] {
                let target = s.folder_path_for(folder, format).unwrap();
                assert!(target.exists(), "{format:?}: missing {}", target.display());
                for (_, path) in s.folder_paths(folder).unwrap() {
                    if path != target {
                        assert!(
                            !path.exists(),
                            "{format:?}: leftover {} for {}",
                            path.display(),
                            folder
                        );
                    }
                }
            }
            for entry in std::fs::read_dir(&root).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert!(!name.contains(".old-"), "leftover backup {name}");
            }
        }

        // Re-selecting the active format also cleans up stale duplicate files.
        let stale = root.join("Inbox.mbox");
        std::fs::copy(root.join("Inbox.parquet"), &stale).unwrap();
        let conv = s.convert_storage_format(StorageFormat::Parquet).unwrap();
        assert!(conv.folders >= 1);
        assert!(!stale.exists());
        assert_eq!(s.read_raw("Inbox", &k1).unwrap(), first);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sqlite_storage_format_roundtrips_and_converts() {
        let root = temp_root("sqlite-format");
        let s = Store::new(&root);
        s.init().unwrap();
        let first = raw("sqlite body one", "alice@example.com");
        let k1 = s.add_message("Inbox", &first, Flags::default()).unwrap();
        s.set_storage_format(StorageFormat::Sqlite);
        assert_eq!(s.read_raw("Inbox", &k1).unwrap(), first);
        s.toggle_flags("Inbox", &k1, Flags::SEEN).unwrap();
        assert!(!root.join("Inbox.parquet").exists());
        assert!(root.join("Inbox.sqlite").is_file());
        let second = raw("sqlite body two", "bob@example.com");
        let k2 = s.add_message("Inbox", &second, Flags::DRAFT).unwrap();
        assert_eq!(s.read_raw("Inbox", &k2).unwrap(), second);
        let metas = s.list_messages("Inbox").unwrap();
        assert_eq!(metas.len(), 2);
        assert!(metas
            .iter()
            .any(|m| m.id == k1 && m.flags.contains(Flags::SEEN)));
        assert!(metas
            .iter()
            .any(|m| m.id == k2 && m.flags.contains(Flags::DRAFT)));
        s.create_folder("Projects/SQLite").unwrap();
        assert!(root.join(".Projects.SQLite.sqlite").is_file());
        assert!(s
            .list_folders()
            .unwrap()
            .iter()
            .any(|i| i == "Projects/SQLite"));
        s.delete_folder("Projects/SQLite").unwrap();
        assert!(!root.join(".Projects.SQLite.sqlite").exists());
        s.set_storage_format(StorageFormat::Parquet);
        s.add_message(
            "Inbox",
            &raw("back to parquet", "carol@example.com"),
            Flags::default(),
        )
        .unwrap();
        assert!(root.join("Inbox.parquet").is_file());
        assert!(!root.join("Inbox.sqlite").exists());
        assert_eq!(s.read_raw("Inbox", &k1).unwrap(), first);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cas_format_dedups_and_recompresses_losslessly() {
        let root = temp_root("cas-format");
        let s = Store::new(&root);
        s.init().unwrap();
        // New stores default to Parquet + ZeroDuck.
        assert_eq!(s.storage_format(), StorageFormat::ParquetZeroDuck);
        s.set_storage_format(StorageFormat::Cas);
        let body = "repeated lossless body text ".repeat(1500);
        let msg = format!(
            "From: alice@example.com\r\nTo: me@example.com\r\nSubject: cas test\r\n\r\n{}",
            body
        )
        .into_bytes();
        let k1 = s.add_message("Inbox", &msg, Flags::SEEN).unwrap();
        let k2 = s.add_message("Inbox", &msg, Flags::FLAGGED).unwrap();
        let cas_path = root.join("Inbox.cas");
        assert!(cas_path.is_file());
        let size = std::fs::metadata(&cas_path).unwrap().len();
        assert!(
            size < msg.len() as u64,
            "CAS should compress and deduplicate: file {} bytes vs one message {} bytes",
            size,
            msg.len()
        );
        assert_eq!(s.read_raw("Inbox", &k1).unwrap(), msg);
        assert_eq!(s.read_raw("Inbox", &k2).unwrap(), msg);
        let metas = s.list_messages("Inbox").unwrap();
        assert_eq!(metas.len(), 2);
        assert!(metas
            .iter()
            .any(|m| m.id == k1 && m.flags.contains(Flags::SEEN)));
        assert!(metas
            .iter()
            .any(|m| m.id == k2 && m.flags.contains(Flags::FLAGGED)));
        // CAS blobs are encrypted at rest too.
        let bytes = std::fs::read(&cas_path).unwrap();
        assert!(!bytes.windows(18).any(|w| w == b"repeated lossless "));
        // Switching formats keeps all rows readable and converts on next save.
        s.set_storage_format(StorageFormat::ParquetZeroDuck);
        s.add_message(
            "Inbox",
            &raw("cas converted", "bob@example.com"),
            Flags::default(),
        )
        .unwrap();
        assert!(!cas_path.exists());
        assert!(root.join("Inbox.parquet").is_file());
        assert_eq!(s.read_raw("Inbox", &k1).unwrap(), msg);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mbox_storage_is_a_plain_standard_mbox_when_unencrypted() {
        let root = temp_root("mbox-tb");
        let s = Store::new(&root);
        s.init().unwrap();
        s.set_encryption_mode(EncryptionMode::None);
        s.set_storage_format(StorageFormat::Mbox);
        let msg = raw("tb mbox", "alice@example.com");
        let key = s.add_message("Inbox", &msg, Flags::SEEN).unwrap();
        let bytes = std::fs::read(root.join("Inbox.mbox")).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.starts_with("From - "), "{}", text);
        let idx = text.find("X-Rustbird-Length: ").unwrap();
        let after = &text[idx..];
        let line_end = after.find('\n').unwrap();
        // The original RFC 5322 header block follows the metadata headers
        // directly, so Thunderbird parses the message as a normal mbox mail.
        assert!(
            after[line_end + 1..].starts_with("From: alice <alice@example.com>\r\n"),
            "{:?}",
            &after[line_end + 1..(line_end + 80).min(after.len())]
        );
        assert_eq!(s.read_raw("Inbox", &key).unwrap(), msg);
        // Import through the standard Thunderbird mbox importer.
        let root2 = temp_root("mbox-tb2");
        let s2 = Store::new(&root2);
        s2.init().unwrap();
        let n = s2.import_mbox("Inbox", &bytes).unwrap();
        assert_eq!(n, 1);
        let metas = s2.list_messages("Inbox").unwrap();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].subject, "tb mbox");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&root2);
    }

    #[test]
    fn mbox_flag_overlay_and_targeted_reads_persist_and_convert() {
        let root = temp_root("mbox-overlay");
        let s = Store::new(&root);
        s.init().unwrap();
        s.set_encryption_mode(EncryptionMode::Aes128Gcm);
        s.set_storage_format(StorageFormat::Mbox);
        let raw1 = raw("mbox overlay one", "alice@example.com");
        let raw2 = raw("mbox overlay two", "bob@example.com");
        let k1 = s.add_message("Inbox", &raw1, Flags::default()).unwrap();
        let k2 = s.add_message("Inbox", &raw2, Flags::default()).unwrap();
        let bytes_before = std::fs::read(root.join("Inbox.mbox")).unwrap();
        s.set_flags("Inbox", &k1, Flags::SEEN | Flags::FLAGGED)
            .unwrap();
        s.set_flags_many("Inbox", &[(k2.clone(), Flags::SEEN)])
            .unwrap();
        // Flag edits are an overlay: the sequential mbox is not rewritten.
        assert_eq!(
            std::fs::read(root.join("Inbox.mbox")).unwrap(),
            bytes_before
        );
        assert!(root.join(MESSAGE_FLAGS_FILE).is_file());

        let metas = s.list_messages("Inbox").unwrap();
        assert!(metas
            .iter()
            .find(|m| m.id == k1)
            .unwrap()
            .flags
            .contains(Flags::FLAGGED));
        assert!(metas
            .iter()
            .find(|m| m.id == k2)
            .unwrap()
            .flags
            .contains(Flags::SEEN));

        // Targeted reader decrypts only the selected message and honors overlay.
        assert_eq!(s.read_raw("Inbox", &k1).unwrap(), raw1);
        let m1 = s.read_message("Inbox", &k1).unwrap();
        assert!(m1.flags.contains(Flags::SEEN));
        assert!(m1.flags.contains(Flags::FLAGGED));
        assert_eq!(s.read_raw("Inbox", &k2).unwrap(), raw2);

        // Fresh Store instance reloads the overlay from disk.
        let s2 = Store::new(&root);
        s2.init().unwrap();
        s2.set_encryption_mode(EncryptionMode::Aes128Gcm);
        s2.set_storage_format(StorageFormat::Mbox);
        assert_eq!(s2.folder_stats("Inbox").unwrap(), (2, 0));
        assert!(s2
            .read_message("Inbox", &k1)
            .unwrap()
            .flags
            .contains(Flags::FLAGGED));
        assert_eq!(s2.read_raw("Inbox", &k2).unwrap(), raw2);

        // Conversion bakes the overlay flags into the new format and clears it.
        s2.convert_storage_format(StorageFormat::Sqlite).unwrap();
        assert!(!root.join("Inbox.mbox").exists());
        assert!(root.join("Inbox.sqlite").is_file());
        assert!(!root.join(MESSAGE_FLAGS_FILE).exists());
        let s3 = Store::new(&root);
        s3.init().unwrap();
        s3.set_encryption_mode(EncryptionMode::Aes128Gcm);
        s3.set_storage_format(StorageFormat::Sqlite);
        assert_eq!(s3.folder_stats("Inbox").unwrap(), (2, 0));
        assert!(s3
            .read_message("Inbox", &k1)
            .unwrap()
            .flags
            .contains(Flags::FLAGGED));
        assert_eq!(s3.read_raw("Inbox", &k2).unwrap(), raw2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_duckdb_storage_format_names_still_load() {
        for legacy in [
            "\"ParquetDuckDb\"",
            "\"parquet-duckdb\"",
            "\"parquet+duckdb\"",
            "\"duckdb\"",
            "\"duckdb-parquet\"",
        ] {
            let format: StorageFormat = serde_json::from_str(legacy).unwrap();
            assert_eq!(format, StorageFormat::ParquetZeroDuck, "{legacy}");
        }
        for alias in [
            "\"parquet-zeroduck\"",
            "\"parquet+zeroduck\"",
            "\"zeroduck\"",
            "\"zeroduck-parquet\"",
        ] {
            let format: StorageFormat = serde_json::from_str(alias).unwrap();
            assert_eq!(format, StorageFormat::ParquetZeroDuck, "{alias}");
        }
        assert_eq!(
            serde_json::to_string(&StorageFormat::ParquetZeroDuck).unwrap(),
            "\"ParquetZeroDuck\""
        );
    }

    #[test]
    fn parquet_zeroduck_format_stores_queryable_header_columns() {
        let root = temp_root("zeroduck-format");
        let s = Store::new(&root);
        s.init().unwrap();
        s.set_storage_format(StorageFormat::ParquetZeroDuck);
        let raw_msg = raw("ZeroDuck subject line", "alice@example.com");
        let k = s.add_message("Inbox", &raw_msg, Flags::SEEN).unwrap();
        assert_eq!(s.read_raw("Inbox", &k).unwrap(), raw_msg);
        assert!(s.list_messages("Inbox").unwrap()[0]
            .flags
            .contains(Flags::SEEN));
        let file = std::fs::File::open(root.join("Inbox.parquet")).unwrap();
        let reader = SerializedFileReader::new(file).unwrap();
        let mut saw_subject = false;
        let mut saw_from = false;
        for row in reader.get_row_iter(None).unwrap() {
            for (name, field) in row.unwrap().get_column_iter() {
                if name == "subject" {
                    if let Field::Bytes(b) = field {
                        saw_subject =
                            String::from_utf8_lossy(b.data()).contains("ZeroDuck subject line");
                    }
                }
                if name == "from_addr" {
                    if let Field::Bytes(b) = field {
                        saw_from = String::from_utf8_lossy(b.data()).contains("alice@example.com");
                    }
                }
            }
        }
        assert!(saw_subject && saw_from);
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn gloda_index_contains_no_plaintext_mail_content() {
        let root = temp_root("gloda-private");
        let s = Store::new(&root);
        s.init().unwrap();
        let raw_msg = raw("very secret subject", "alice@example.com");
        let body_marker = b"confidential payload xyzzy";
        let mut full = raw_msg.clone();
        full.extend_from_slice(body_marker);
        let k = s.add_message("Inbox", &full, Flags::SEEN).unwrap();
        s.reconcile_gloda().unwrap();
        let hits = s
            .search_folder("Inbox", &SearchQuery::parse("confidential xyzzy"))
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, k);
        let db = root.join("gloda.sqlite3");
        let mut bytes = std::fs::read(&db).unwrap();
        for ext in ["sqlite3-wal", "sqlite3-shm"] {
            if let Ok(extra) = std::fs::read(db.with_extension(ext)) {
                bytes.extend_from_slice(&extra);
            }
        }
        for needle in [
            b"very secret subject".as_slice(),
            b"confidential payload xyzzy".as_slice(),
            b"alice@example.com".as_slice(),
        ] {
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle),
                "gloda index leaked plaintext: {:?}",
                String::from_utf8_lossy(needle)
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn search_text_index_and_message_cache_work() {
        let root = temp_root("text-index");
        let s = Store::new(&root);
        s.init().unwrap();
        let k1 = s
            .add_message(
                "Inbox",
                &raw("alpha needle body", "alice@example.com"),
                Flags::default(),
            )
            .unwrap();
        let k2 = s
            .add_message(
                "Inbox",
                &raw("beta other body", "bob@example.com"),
                Flags::default(),
            )
            .unwrap();
        s.reconcile_gloda().unwrap();
        let cancel = AtomicBool::new(false);
        // Before prewarm there is no in-memory body index.
        assert!(s
            .search_text_ids_cancellable("Inbox", "needle", &cancel)
            .unwrap()
            .is_none());
        assert_eq!(s.prewarm_search_text_index("Inbox").unwrap(), 2);
        let ids = s
            .search_text_ids_cancellable("Inbox", "needle", &cancel)
            .unwrap()
            .unwrap();
        assert_eq!(ids.len(), 1);
        assert!(ids.contains(&k1));
        let ids = s
            .search_text_ids_cancellable("Inbox", "other", &cancel)
            .unwrap()
            .unwrap();
        assert_eq!(ids.len(), 1);
        assert!(ids.contains(&k2));
        // Cancellation stops the scan cleanly.
        cancel.store(true, Ordering::Relaxed);
        let _ = s
            .search_text_ids_cancellable("Inbox", "body", &cancel)
            .unwrap();
        cancel.store(false, Ordering::Relaxed);

        // Decoded message cache returns the current flags after an overlay edit.
        let m1 = s.read_message("Inbox", &k1).unwrap();
        assert!(!m1.flags.contains(Flags::SEEN));
        s.toggle_flags("Inbox", &k1, Flags::SEEN).unwrap();
        let m2 = s.read_message("Inbox", &k1).unwrap();
        assert!(m2.flags.contains(Flags::SEEN));
        s.prefetch_messages("Inbox", std::slice::from_ref(&k2));
        assert_eq!(
            s.read_message("Inbox", &k2).unwrap().subject,
            "beta other body"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parquet_targeted_reads_and_flag_overlay_persist_across_reload_rotation_conversion() {
        let root = temp_root("parquet-overlay");
        let s = Store::new(&root);
        s.init().unwrap();
        let mut items = Vec::new();
        for i in 0..150u32 {
            let msg = raw(&format!("overlay message {i:03}"), "alice@example.com");
            let flags = if i % 2 == 0 {
                Flags::SEEN
            } else {
                Flags::default()
            };
            let key = s.add_message("Inbox", &msg, flags).unwrap();
            items.push((key, msg, flags));
        }
        let parquet_path = root.join("Inbox.parquet");
        {
            let file = std::fs::File::open(&parquet_path).unwrap();
            let reader = SerializedFileReader::new(file).unwrap();
            assert!(
                reader.metadata().num_row_groups() > 1,
                "expected multiple row groups for targeted reads"
            );
        }
        // Direct key -> row reads work across row-group boundaries.
        for idx in [0usize, 10, 63, 64, 127, 149] {
            let (key, raw_msg, flags) = &items[idx];
            let msg = s.read_message("Inbox", key).unwrap();
            assert_eq!(s.read_raw("Inbox", key).unwrap(), *raw_msg);
            assert_eq!(msg.flags, *flags);
            assert_eq!(msg.subject, format!("overlay message {idx:03}"));
        }

        // A flag change is tiny and leaves the Parquet archive untouched.
        let before = std::fs::read(&parquet_path).unwrap();
        let target = items[75].0.clone();
        let new_flags = Flags::SEEN | Flags::FLAGGED | Flags::ANSWERED;
        s.set_flags("Inbox", &target, new_flags).unwrap();
        assert_eq!(std::fs::read(&parquet_path).unwrap(), before);
        let overlay_path = root.join(MESSAGE_FLAGS_FILE);
        assert!(overlay_path.is_file());
        let sealed = std::fs::read(&overlay_path).unwrap();
        assert!(secure::is_vault_data(&sealed));
        assert!(
            !sealed.windows(target.len()).any(|w| w == target.as_bytes()),
            "overlay must not leak message keys in plaintext"
        );
        assert_eq!(s.read_message("Inbox", &target).unwrap().flags, new_flags);
        assert_eq!(s.flags_by_key("Inbox").unwrap()[&target], new_flags);
        let meta = s
            .list_messages("Inbox")
            .unwrap()
            .into_iter()
            .find(|m| m.id == target)
            .unwrap();
        assert_eq!(meta.flags, new_flags);
        assert_eq!(s.read_raw("Inbox", &target).unwrap(), items[75].1);

        // A fresh Store on the same folder reloads the encrypted overlay.
        let s2 = Store::new(&root);
        assert_eq!(s2.read_message("Inbox", &target).unwrap().flags, new_flags);
        assert_eq!(s2.read_raw("Inbox", &target).unwrap(), items[75].1);
        let second = items[10].0.clone();
        let second_flags = Flags::SEEN | Flags::FLAGGED;
        assert_eq!(
            s2.set_flags_many("Inbox", &[(second.clone(), second_flags)])
                .unwrap(),
            1
        );
        assert_eq!(
            s2.read_message("Inbox", &second).unwrap().flags,
            second_flags
        );

        // Adding a message bakes the overlay into the new archive and clears
        // the sidecar; a reload still sees both edits in the Parquet flags.
        s2.add_message(
            "Inbox",
            &raw("overlay trigger rewrite", "bob@example.com"),
            Flags::default(),
        )
        .unwrap();
        assert!(!overlay_path.exists());
        let s3 = Store::new(&root);
        assert_eq!(s3.read_message("Inbox", &target).unwrap().flags, new_flags);
        assert_eq!(
            s3.read_message("Inbox", &second).unwrap().flags,
            second_flags
        );

        // Full key rotation bakes pending overlay flags and removes the sidecar.
        let k3 = items[100].0.clone();
        let f3 = Flags::SEEN | Flags::ANSWERED;
        s3.set_flags("Inbox", &k3, f3).unwrap();
        assert!(overlay_path.is_file());
        let rot = s3.rotate_key_rewrite().unwrap();
        assert!(!rot.envelope_only);
        assert!(!overlay_path.exists());
        assert_eq!(s3.read_message("Inbox", &k3).unwrap().flags, f3);
        let s4 = Store::new(&root);
        assert_eq!(s4.read_message("Inbox", &k3).unwrap().flags, f3);
        assert_eq!(s4.read_raw("Inbox", &k3).unwrap(), items[100].1);

        // Format conversion carries overlay flags into the new format.
        let k4 = items[120].0.clone();
        let f4 = Flags::FLAGGED | Flags::DRAFT;
        s4.set_flags("Inbox", &k4, f4).unwrap();
        assert!(overlay_path.is_file());
        s4.convert_storage_format(StorageFormat::Mbox).unwrap();
        assert!(!overlay_path.exists());
        let s5 = Store::new(&root);
        assert_eq!(s5.read_message("Inbox", &k4).unwrap().flags, f4);
        assert_eq!(s5.read_raw("Inbox", &k4).unwrap(), items[120].1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parquet_delete_messages_uses_delta_and_persists() {
        let root = temp_root("delta-delete");
        let s = Store::new(&root);
        s.init().unwrap();
        s.set_storage_format(StorageFormat::ParquetZeroDuck);
        let raws = vec![
            raw("delta one", "a@example.com"),
            raw("delta two", "b@example.com"),
            raw("delta three", "c@example.com"),
        ];
        let keys = s
            .add_messages_raw(
                "Inbox",
                &raws.iter().map(|r| (r.clone(), Flags::SEEN)).collect::<Vec<_>>(),
            )
            .unwrap();
        let inbox_path = root.join("Inbox.parquet");
        let before = std::fs::read(&inbox_path).unwrap();
        let del: Vec<(String, String)> = keys
            .iter()
            .take(2)
            .map(|k| ("Inbox".to_string(), k.clone()))
            .collect();
        let deleted = s.delete_messages(&del).unwrap();
        assert_eq!(deleted.len(), 2);
        // The huge Parquet archive is untouched; the delta sidecar is sealed.
        assert_eq!(std::fs::read(&inbox_path).unwrap(), before);
        assert!(root.join(MESSAGE_DELTA_FILE).is_file());
        assert_eq!(s.list_messages("Inbox").unwrap().len(), 1);
        assert_eq!(s.list_messages("Trash").unwrap().len(), 2);
        let s2 = Store::new(&root);
        s2.init().unwrap();
        s2.set_storage_format(StorageFormat::ParquetZeroDuck);
        assert_eq!(s2.list_messages("Inbox").unwrap().len(), 1);
        assert_eq!(s2.list_messages("Trash").unwrap().len(), 2);
        let moved_key = deleted[0].clone();
        assert_eq!(
            s2.read_message("Trash", &moved_key).unwrap().subject,
            "delta one"
        );
        assert_eq!(
            s2.search_folder("Trash", &SearchQuery::parse("delta one"))
                .unwrap()
                .len(),
            1
        );
        // A full rewrite/conversion bakes the delta into the archive and clears it.
        s2.convert_storage_format(StorageFormat::Mbox).unwrap();
        assert!(!root.join(MESSAGE_DELTA_FILE).exists());
        let s3 = Store::new(&root);
        s3.init().unwrap();
        s3.set_storage_format(StorageFormat::Mbox);
        assert_eq!(s3.list_messages("Inbox").unwrap().len(), 1);
        assert_eq!(s3.list_messages("Trash").unwrap().len(), 2);
        assert_eq!(
            s3.read_message("Trash", &moved_key).unwrap().subject,
            "delta one"
        );
        let exp: Vec<(String, String)> = deleted
            .iter()
            .map(|k| ("Trash".to_string(), k.clone()))
            .collect();
        assert_eq!(s3.delete_messages(&exp).unwrap().len(), 2);
        assert!(s3.list_messages("Trash").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn delete_messages_routes_each_account_row_to_its_own_trash() {
        let root = temp_root("multi-account-delete");
        let s = Store::new(&root);
        s.init().unwrap();
        s.set_storage_format(StorageFormat::ParquetZeroDuck);
        for account in ["acc-a", "acc-b"] {
            s.create_folder(&format!("{account}/Inbox")).unwrap();
        }
        let ka = s
            .add_message("acc-a/Inbox", &raw("alpha", "a@example.com"), Flags::SEEN)
            .unwrap();
        let kb = s
            .add_message("acc-b/Inbox", &raw("beta", "b@example.com"), Flags::default())
            .unwrap();
        // The merged All accounts list is built from each row's real folder.
        let mut targets = Vec::new();
        for folder in ["acc-a/Inbox", "acc-b/Inbox"] {
            for meta in s.list_messages(folder).unwrap() {
                assert_eq!(meta.folder.as_ref(), folder);
                targets.push((meta.folder.to_string(), meta.id));
            }
        }
        assert_eq!(targets.len(), 2);
        let deleted = s.delete_messages(&targets).unwrap();
        assert_eq!(deleted.len(), 2);
        assert!(s.list_messages("acc-a/Inbox").unwrap().is_empty());
        assert!(s.list_messages("acc-b/Inbox").unwrap().is_empty());
        // Each account's Trash was created in that account's namespace and
        // received only that account's message.
        let trash_a = s.list_messages("acc-a/Trash").unwrap();
        let trash_b = s.list_messages("acc-b/Trash").unwrap();
        assert_eq!(trash_a.len(), 1);
        assert_eq!(trash_b.len(), 1);
        assert_eq!(trash_a[0].id, ka);
        assert_eq!(trash_b[0].id, kb);
        assert_eq!(trash_a[0].folder.as_ref(), "acc-a/Trash");
        assert_eq!(trash_b[0].folder.as_ref(), "acc-b/Trash");
        // The outbound journal carries the real per-account source and
        // destination folders so sync moves the right account's message.
        let ops = s.journal_ops();
        for (key, from, to) in [
            (ka.as_str(), "acc-a/Inbox", "acc-a/Trash"),
            (kb.as_str(), "acc-b/Inbox", "acc-b/Trash"),
        ] {
            assert!(ops.iter().any(|e| matches!(
                &e.op,
                OutboundOp::Move { key: k, from: f, to: t }
                    if k == key && f == from && t == to
            )));
        }
        // Deleting from the merged Trash expunges each message in its own
        // account's Trash.
        let mut trashed = Vec::new();
        for folder in ["acc-a/Trash", "acc-b/Trash"] {
            for meta in s.list_messages(folder).unwrap() {
                trashed.push((meta.folder.to_string(), meta.id));
            }
        }
        assert_eq!(s.delete_messages(&trashed).unwrap().len(), 2);
        assert!(s.list_messages("acc-a/Trash").unwrap().is_empty());
        assert!(s.list_messages("acc-b/Trash").unwrap().is_empty());
        assert!(s.read_message("acc-a/Trash", &ka).is_err());
        assert!(s.read_message("acc-b/Trash", &kb).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parquet_writer_keeps_metadata_footer_compact() {
        let root = temp_root("parquet-footer");
        let s = Store::new(&root);
        s.init().unwrap();
        s.set_storage_format(StorageFormat::ParquetZeroDuck);
        let mut keys = Vec::new();
        for i in 0..10 {
            let mut raw = raw(&format!("compact {i}"), "a@example.com");
            // Distinct large bodies make raw min/max statistics huge if the
            // writer accidentally enables them.
            raw.extend(std::iter::repeat_n((i as u8).wrapping_mul(17), 150_000));
            keys.push(s.add_message("Inbox", &raw, Flags::SEEN).unwrap());
        }
        let path = root.join("Inbox.parquet");
        let len = std::fs::metadata(&path).unwrap().len();
        let mut file = std::fs::File::open(&path).unwrap();
        use std::io::{Read, Seek, SeekFrom};
        file.seek(SeekFrom::End(-8)).unwrap();
        let mut tail = [0u8; 8];
        file.read_exact(&mut tail).unwrap();
        let footer_len = u32::from_le_bytes(tail[..4].try_into().unwrap()) as u64;
        assert!(len > 1_000_000);
        assert!(
            footer_len < 16 * 1024,
            "footer should stay tiny, got {footer_len} bytes"
        );
        let s2 = Store::new(&root);
        s2.init().unwrap();
        s2.set_storage_format(StorageFormat::ParquetZeroDuck);
        for (i, key) in keys.iter().enumerate() {
            let m = s2.read_message("Inbox", key).unwrap();
            assert_eq!(m.subject, format!("compact {i}"));
            assert_eq!(s2.read_raw("Inbox", key).unwrap().len(), 150_000 + raw(&format!("compact {i}"), "a@example.com").len());
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
