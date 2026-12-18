// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Settings/profile backup helpers.

use rustbird_core::secure;
use std::io::{Read, Write};
use std::path::Path;

pub const BACKUP_FORMAT: &str = "rustbird-settings-backup";
pub const BACKUP_FILES: &[&str] = &[
    "accounts.json",
    "settings.json",
    "addressbook.json",
    "templates.json",
    "spam.json",
    "oauth.json",
    "invites.json",
    ".env",
];

pub fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn parse_env_pairs(contents: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim();
            let bytes = v.as_bytes();
            let v = if bytes.len() >= 2
                && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
                    || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
            {
                &v[1..v.len() - 1]
            } else {
                v
            };
            out.push((k.trim().to_string(), v.to_string()));
        }
    }
    out
}

/// Load `<profile>/.env` into the process environment, overwriting stale
/// values so edits to the profile's `.env` take effect on the next
/// sync/send without restarting. Empty values and invalid names are skipped.
pub fn load_profile_env(profile_dir: &Path) {
    let path = profile_dir.join(".env");
    let Ok(bytes) = secure::read_profile_bytes(profile_dir, &path) else {
        return;
    };
    let text = String::from_utf8_lossy(&bytes);
    for (k, v) in parse_env_pairs(&text) {
        let valid_key = !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if valid_key && !v.is_empty() {
            std::env::set_var(k, v);
        }
    }
}

pub fn write_profile_env(profile_dir: &Path, updates: &[(String, String)]) -> std::io::Result<()> {
    let path = profile_dir.join(".env");
    let existing = secure::read_profile_bytes(profile_dir, &path)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();
    let mut pairs = parse_env_pairs(&existing);
    for (k, v) in updates {
        if let Some(slot) = pairs.iter_mut().find(|(ek, _)| ek == k) {
            slot.1 = v.clone();
        } else {
            pairs.push((k.clone(), v.clone()));
        }
    }
    let mut out = String::new();
    for (k, v) in pairs {
        out.push_str(&format!("{}={}\n", k, v));
    }
    secure::write_profile_bytes(profile_dir, &path, out.as_bytes(), true)
}

pub fn b64e(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn b64d(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

fn excluded_profile_dir(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "mail" | "backups" | "pdf-preview" | "sync"
    )
}

fn excluded_profile_file(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n == "gloda.sqlite3"
        || n == "gloda.sqlite3-wal"
        || n == "gloda.sqlite3-shm"
        || n == "last-sync.log"
        || n == ".rustbird-key"
        || n.starts_with("accounts.json.bak")
}

/// Collect extra profile files (calendars, signatures, saved searches, …)
/// as base64 strings for the encrypted backup payload. Mail folders,
/// backups, previews, sync state and the Gloda index are left out.
pub fn collect_profile_files(profile_dir: &Path) -> serde_json::Map<String, serde_json::Value> {
    fn walk(
        root: &Path,
        dir: &Path,
        top: bool,
        out: &mut serde_json::Map<String, serde_json::Value>,
    ) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
                continue;
            }
            if path.is_dir() {
                if top && excluded_profile_dir(&name) {
                    continue;
                }
                walk(root, &path, false, out);
            } else if path.is_file() {
                if top && (BACKUP_FILES.contains(&name.as_str()) || excluded_profile_file(&name)) {
                    continue;
                }
                let Ok(rel) = path.strip_prefix(root) else {
                    continue;
                };
                let rel = rel.to_string_lossy().replace('\\', "/");
                if let Ok(bytes) = secure::read_profile_bytes(root, &path) {
                    out.insert(rel, serde_json::Value::String(b64e(&bytes)));
                }
            }
        }
    }
    let mut out = serde_json::Map::new();
    walk(profile_dir, profile_dir, true, &mut out);
    out
}

/// Restore files from the backup's `profile_files` map. Path traversal and
/// transient/excluded locations are rejected.
pub fn restore_profile_files(
    profile_dir: &Path,
    value: &serde_json::Value,
) -> Result<usize, String> {
    let Some(obj) = value.as_object() else {
        return Ok(0);
    };
    let mut count = 0usize;
    for (rel, content) in obj {
        let Some(text) = content.as_str() else {
            continue;
        };
        let rel = rel.replace('\\', "/");
        let rel = rel.trim_start_matches('/');
        let mut parts: Vec<&str> = Vec::new();
        let mut bad = rel.is_empty();
        for part in rel.split('/') {
            if part.is_empty() || part == "." || part == ".." || part.contains(':') {
                bad = true;
                break;
            }
            parts.push(part);
        }
        if bad || parts.is_empty() {
            continue;
        }
        if excluded_profile_dir(parts[0]) {
            continue;
        }
        if parts.len() == 1 && (BACKUP_FILES.contains(&parts[0]) || excluded_profile_file(parts[0]))
        {
            continue;
        }
        let Some(bytes) = b64d(text) else {
            continue;
        };
        let path = profile_dir.join(parts.iter().collect::<std::path::PathBuf>());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        secure::write_profile_bytes(profile_dir, &path, &bytes, true)
            .map_err(|e| format!("{}: {}", rel, e))?;
        count += 1;
    }
    Ok(count)
}

fn compress_backup_plain(plain: &[u8]) -> Result<Vec<u8>, String> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    enc.write_all(plain)
        .map_err(|_| "compression failed".to_string())?;
    enc.finish().map_err(|_| "compression failed".to_string())
}

fn decompress_backup_plain(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut dec = flate2::read::GzDecoder::new(data);
    let mut out = Vec::new();
    dec.read_to_end(&mut out)
        .map_err(|_| "backup compression stream is damaged".to_string())?;
    Ok(out)
}

fn backup_json_from_plain(plain: &[u8]) -> Result<serde_json::Value, String> {
    let bytes = if plain.len() >= 2 && plain[0] == 0x1f && plain[1] == 0x8b {
        decompress_backup_plain(plain)?
    } else {
        plain.to_vec()
    };
    serde_json::from_slice(&bytes).map_err(|e| format!("backup content is bad ({})", e))
}
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

const BACKUP_PEPPER: &[u8] = b"rustbird-settings-backup-key-v3:6f1d0c9a4b7e2f85";

pub const BACKUP_NEEDS_KEY: &str = "this backup needs its separate key file";

const OPAQUE_SALT_LEN: usize = 16;
const OPAQUE_NONCE_LEN: usize = 12;
const OPAQUE_HEADER_LEN: usize = OPAQUE_SALT_LEN + OPAQUE_NONCE_LEN;
const OPAQUE_MASKED_KEY_LEN: usize = 32;
const OPAQUE_TAG_LEN: usize = 16;

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut out = [0u8; N];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| "random generator failed".to_string())?;
    Ok(out)
}

pub fn random_filename() -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let bytes = random_bytes::<32>().expect("OS secure random generator unavailable");
    let len = 8 + (bytes[0] as usize % 17);
    let mut out = String::with_capacity(len);
    for i in 0..len {
        let v = bytes[(i + 1) % bytes.len()] as usize + i * 17 + bytes[0] as usize;
        out.push(CHARS[v % CHARS.len()] as char);
    }
    out
}

fn derive_standalone_key(salt: &[u8; OPAQUE_SALT_LEN], nonce: &[u8; OPAQUE_NONCE_LEN]) -> [u8; 32] {
    use ring::digest;
    let mut ctx = digest::Context::new(&digest::SHA256);
    ctx.update(BACKUP_PEPPER);
    ctx.update(salt);
    ctx.update(nonce);
    let d = ctx.finish();
    let mut key = [0u8; 32];
    key.copy_from_slice(d.as_ref());
    key
}

fn parse_separate_key(key: &str) -> Result<[u8; 32], String> {
    let key = key.trim();
    let key = key.strip_prefix("rustbird-key:").unwrap_or(key).trim();
    if key.len() != 64 {
        return Err("the separate key is not valid".into());
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = (key.as_bytes()[i * 2] as char)
            .to_digit(16)
            .ok_or_else(|| "the separate key is not valid".to_string())?;
        let lo = (key.as_bytes()[i * 2 + 1] as char)
            .to_digit(16)
            .ok_or_else(|| "the separate key is not valid".to_string())?;
        *slot = (hi * 16 + lo) as u8;
    }
    Ok(out)
}

fn open_aead(key_bytes: &[u8; 32], nonce_bytes: &[u8; 12], mut data: Vec<u8>) -> Option<Vec<u8>> {
    use ring::aead;
    let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, key_bytes).ok()?;
    let key = aead::LessSafeKey::new(unbound);
    let nonce = aead::Nonce::assume_unique_for_key(*nonce_bytes);
    key.open_in_place(nonce, aead::Aad::empty(), &mut data)
        .ok()
        .map(|pt| pt.to_vec())
}

pub fn backup_seal_opaque(
    plaintext: &str,
    separate_key: bool,
) -> Result<(Vec<u8>, Option<String>), String> {
    use ring::aead;
    let salt = random_bytes::<OPAQUE_SALT_LEN>()?;
    let nonce = random_bytes::<OPAQUE_NONCE_LEN>()?;
    let key_bytes = random_bytes::<32>()?;
    let key_text = if separate_key {
        Some(hex_encode(&key_bytes))
    } else {
        None
    };
    let pad_len = (random_bytes::<2>()?[0] as usize) % 512;
    let mut in_out = Vec::with_capacity(plaintext.len() + pad_len + 16);
    in_out.extend_from_slice(plaintext.as_bytes());
    if pad_len > 0 {
        const WS: &[u8] = b" \t\n";
        let pad = random_bytes::<2>()?;
        let raw: Vec<u8> = (0..pad_len)
            .map(|i| WS[((pad[i % 2] as usize) + i) % WS.len()])
            .collect();
        in_out.extend_from_slice(&raw);
    }
    let compressed = compress_backup_plain(&in_out)?;
    let mut in_out = compressed;
    let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, &key_bytes)
        .map_err(|_| "cipher init failed".to_string())?;
    let key = aead::LessSafeKey::new(unbound);
    let nonce_obj = aead::Nonce::assume_unique_for_key(nonce);
    key.seal_in_place_append_tag(nonce_obj, aead::Aad::empty(), &mut in_out)
        .map_err(|_| "encrypt failed".to_string())?;
    let mut out = Vec::with_capacity(
        OPAQUE_HEADER_LEN
            + if separate_key {
                0
            } else {
                OPAQUE_MASKED_KEY_LEN
            }
            + in_out.len(),
    );
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    if !separate_key {
        let masked = backup_mask_key(&key_bytes, &salt, &nonce);
        out.extend_from_slice(&masked);
    }
    out.extend_from_slice(&in_out);
    Ok((out, key_text))
}

fn try_open_standalone(bytes: &[u8]) -> Option<Result<serde_json::Value, String>> {
    if bytes.len() < OPAQUE_HEADER_LEN + OPAQUE_TAG_LEN {
        return None;
    }
    let mut salt = [0u8; OPAQUE_SALT_LEN];
    salt.copy_from_slice(&bytes[..OPAQUE_SALT_LEN]);
    let mut nonce = [0u8; OPAQUE_NONCE_LEN];
    nonce.copy_from_slice(&bytes[OPAQUE_SALT_LEN..OPAQUE_HEADER_LEN]);
    if bytes.len() >= OPAQUE_HEADER_LEN + OPAQUE_MASKED_KEY_LEN + OPAQUE_TAG_LEN {
        let mut masked = [0u8; OPAQUE_MASKED_KEY_LEN];
        masked
            .copy_from_slice(&bytes[OPAQUE_HEADER_LEN..OPAQUE_HEADER_LEN + OPAQUE_MASKED_KEY_LEN]);
        let key = backup_mask_key(&masked, &salt, &nonce);
        if let Some(pt) = open_aead(
            &key,
            &nonce,
            bytes[OPAQUE_HEADER_LEN + OPAQUE_MASKED_KEY_LEN..].to_vec(),
        ) {
            return Some(backup_json_from_plain(&pt));
        }
    }
    let derived = derive_standalone_key(&salt, &nonce);
    if let Some(pt) = open_aead(&derived, &nonce, bytes[OPAQUE_HEADER_LEN..].to_vec()) {
        return Some(backup_json_from_plain(&pt));
    }
    None
}

pub fn backup_needs_key(bytes: &[u8]) -> bool {
    let trimmed = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let first = trimmed.iter().copied().find(|b| !b.is_ascii_whitespace());
    if first == Some(b'{') {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(trimmed) {
            if v.get("format").and_then(|x| x.as_str()) == Some(BACKUP_FORMAT) {
                return v.get("version").and_then(|x| x.as_u64()) == Some(5);
            }
        }
    }
    try_open_standalone(bytes).is_none()
}

pub fn backup_open_bytes(bytes: &[u8], key: Option<&str>) -> Result<serde_json::Value, String> {
    let trimmed = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let first = trimmed.iter().copied().find(|b| !b.is_ascii_whitespace());
    if first == Some(b'{') {
        if let Ok(text) = std::str::from_utf8(trimmed) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(text) {
                if v.get("format").and_then(|x| x.as_str()) == Some(BACKUP_FORMAT) {
                    return backup_open(text, key);
                }
            }
        }
    }
    if bytes.len() < OPAQUE_HEADER_LEN + OPAQUE_TAG_LEN {
        return Err("backup file is damaged".into());
    }
    if let Some(res) = try_open_standalone(bytes) {
        return res;
    }
    let mut nonce = [0u8; OPAQUE_NONCE_LEN];
    nonce.copy_from_slice(&bytes[OPAQUE_SALT_LEN..OPAQUE_HEADER_LEN]);
    let data = bytes[OPAQUE_HEADER_LEN..].to_vec();
    let Some(key) = key.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(BACKUP_NEEDS_KEY.to_string());
    };
    let key_bytes = parse_separate_key(key)?;
    let Some(pt) = open_aead(&key_bytes, &nonce, data) else {
        return Err("wrong separate key or damaged backup file".into());
    };
    backup_json_from_plain(&pt)
}

/// Open an existing backup with its current key (if any), then re-encrypt
/// its payload under brand-new random backup key material. Returns the new
/// file bytes plus the new separate key when the original used one (or
/// `force_separate` is set). Fails when the old backup cannot be decrypted.
pub fn rotate_saved_backup(
    bytes: &[u8],
    old_key: Option<&str>,
    force_separate: bool,
) -> Result<(Vec<u8>, Option<String>, bool), String> {
    let needs_separate = backup_needs_key(bytes);
    let value = backup_open_bytes(bytes, old_key)?;
    let plain = serde_json::to_string(&value).map_err(|e| e.to_string())?;
    let separate = needs_separate || force_separate;
    let (new_bytes, new_key) = backup_seal_opaque(&plain, separate)?;
    Ok((new_bytes, new_key, separate))
}

pub fn backup_mask_key(key: &[u8; 32], salt: &[u8], nonce: &[u8]) -> [u8; 32] {
    use ring::digest;
    let mut ctx = digest::Context::new(&digest::SHA256);
    ctx.update(BACKUP_PEPPER);
    ctx.update(salt);
    ctx.update(nonce);
    let mask = ctx.finish();
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = key[i] ^ mask.as_ref()[i];
    }
    out
}

pub fn backup_seal(plaintext: &str, passphrase: Option<&str>) -> Result<String, String> {
    backup_seal_mode(plaintext, passphrase, false).map(|(s, _)| s)
}

pub fn backup_seal_separate(plaintext: &str) -> Result<(String, String), String> {
    let (text, key) = backup_seal_mode(plaintext, None, true)?;
    Ok((text, key.unwrap_or_default()))
}

fn backup_seal_mode(
    plaintext: &str,
    passphrase: Option<&str>,
    separate_key: bool,
) -> Result<(String, Option<String>), String> {
    use ring::aead;
    use ring::rand::{SecureRandom, SystemRandom};
    let rng = SystemRandom::new();
    let mut salt = [0u8; 16];
    rng.fill(&mut salt)
        .map_err(|_| "random generator failed".to_string())?;
    let mut nonce_bytes = [0u8; 12];
    rng.fill(&mut nonce_bytes)
        .map_err(|_| "random generator failed".to_string())?;
    let mut key_bytes = [0u8; 32];
    let mut masked_key: Option<[u8; 32]> = None;
    let mut key_text: Option<String> = None;
    let version: u64 = if separate_key {
        rng.fill(&mut key_bytes)
            .map_err(|_| "random generator failed".to_string())?;
        key_text = Some(hex_encode(&key_bytes));
        5
    } else {
        match passphrase.map(|s| s.trim()).filter(|s| !s.is_empty()) {
            Some(pw) => {
                let iter = std::num::NonZeroU32::new(200_000)
                    .ok_or_else(|| "bad iterations".to_string())?;
                ring::pbkdf2::derive(
                    ring::pbkdf2::PBKDF2_HMAC_SHA256,
                    iter,
                    &salt,
                    pw.as_bytes(),
                    &mut key_bytes,
                );
                4
            }
            None => {
                rng.fill(&mut key_bytes)
                    .map_err(|_| "random generator failed".to_string())?;
                masked_key = Some(backup_mask_key(&key_bytes, &salt, &nonce_bytes));
                3
            }
        }
    };
    let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, &key_bytes)
        .map_err(|_| "cipher init failed".to_string())?;
    let key = aead::LessSafeKey::new(unbound);
    let nonce = aead::Nonce::assume_unique_for_key(nonce_bytes);
    let mut in_out = plaintext.as_bytes().to_vec();
    key.seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut in_out)
        .map_err(|_| "encrypt failed".to_string())?;
    let out = match version {
        3 => serde_json::json!({
            "format": BACKUP_FORMAT,
            "version": 3,
            "cipher": "aes-256-gcm",
            "key": "sha256-scrambled",
            "salt": b64e(&salt),
            "nonce": b64e(&nonce_bytes),
            "scrambled_key": b64e(&masked_key.unwrap_or([0u8; 32])),
            "data": b64e(&in_out),
        }),
        5 => serde_json::json!({
            "format": BACKUP_FORMAT,
            "version": 5,
            "cipher": "aes-256-gcm",
            "key": "separate-key",
            "salt": b64e(&salt),
            "nonce": b64e(&nonce_bytes),
            "data": b64e(&in_out),
        }),
        _ => serde_json::json!({
            "format": BACKUP_FORMAT,
            "version": 4,
            "cipher": "aes-256-gcm",
            "key": "pbkdf2-sha256",
            "iterations": 200_000,
            "salt": b64e(&salt),
            "nonce": b64e(&nonce_bytes),
            "data": b64e(&in_out),
        }),
    };
    Ok((out.to_string(), key_text))
}

pub fn backup_open(text: &str, passphrase: Option<&str>) -> Result<serde_json::Value, String> {
    use ring::{aead, pbkdf2};
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("not valid JSON ({})", e))?;
    if v.get("format").and_then(|x| x.as_str()) != Some(BACKUP_FORMAT) {
        return Err("not a Rustbird backup file".into());
    }
    let version = v.get("version").and_then(|x| x.as_u64()).unwrap_or(0);
    if version != 3 && version != 4 && version != 5 {
        return Err("unsupported backup version".into());
    }
    let salt = v
        .get("salt")
        .and_then(|x| x.as_str())
        .and_then(b64d)
        .ok_or_else(|| "backup has no salt".to_string())?;
    let nonce_vec = v
        .get("nonce")
        .and_then(|x| x.as_str())
        .and_then(b64d)
        .ok_or_else(|| "backup has no nonce".to_string())?;
    let mut data = v
        .get("data")
        .and_then(|x| x.as_str())
        .and_then(b64d)
        .ok_or_else(|| "backup has no data".to_string())?;
    if nonce_vec.len() != 12 || salt.len() < 8 {
        return Err("backup header is damaged".into());
    }
    let mut nonce_bytes = [0u8; 12];
    nonce_bytes.copy_from_slice(&nonce_vec);
    let key_bytes: [u8; 32] = if version == 3 {
        let masked_vec = v
            .get("scrambled_key")
            .and_then(|x| x.as_str())
            .and_then(b64d)
            .ok_or_else(|| "backup has no key".to_string())?;
        if masked_vec.len() != 32 {
            return Err("backup header is damaged".into());
        }
        let mut masked = [0u8; 32];
        masked.copy_from_slice(&masked_vec);
        backup_mask_key(&masked, &salt, &nonce_bytes)
    } else if version == 5 {
        let key = passphrase
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "this backup uses a separate key. Paste the saved key (or place <backup>.key next to it) first"
                    .to_string()
            })?;
        let key = key.strip_prefix("rustbird-key:").unwrap_or(key).trim();
        if key.len() != 64 {
            return Err("the separate key is not a valid Rustbird key".into());
        }
        let mut out = [0u8; 32];
        for (i, slot) in out.iter_mut().enumerate() {
            let hi = (key.as_bytes()[i * 2] as char)
                .to_digit(16)
                .ok_or_else(|| "the separate key is not a valid Rustbird key".to_string())?;
            let lo = (key.as_bytes()[i * 2 + 1] as char)
                .to_digit(16)
                .ok_or_else(|| "the separate key is not a valid Rustbird key".to_string())?;
            *slot = (hi * 16 + lo) as u8;
        }
        out
    } else {
        let pw = passphrase
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "this backup is locked with a password".to_string())?;
        let iterations = v
            .get("iterations")
            .and_then(|x| x.as_u64())
            .unwrap_or(200_000) as u32;
        let iter = std::num::NonZeroU32::new(iterations.max(1))
            .ok_or_else(|| "backup header is damaged".to_string())?;
        let mut key_bytes = [0u8; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            iter,
            &salt,
            pw.as_bytes(),
            &mut key_bytes,
        );
        key_bytes
    };
    let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, &key_bytes)
        .map_err(|_| "cipher init failed".to_string())?;
    let key = aead::LessSafeKey::new(unbound);
    let nonce = aead::Nonce::assume_unique_for_key(nonce_bytes);
    let pt = key
        .open_in_place(nonce, aead::Aad::empty(), &mut data)
        .map_err(|_| match version {
            4 => "wrong password or damaged backup file".to_string(),
            5 => "wrong separate key or damaged backup file".to_string(),
            _ => "backup file is damaged".to_string(),
        })?;
    serde_json::from_slice(pt).map_err(|e| format!("backup content is bad ({})", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_backup_compresses_and_profile_files_roundtrip() {
        let plain = format!(
            "{{\"files\":{{\"accounts.json\":\"{}\"}}}}",
            "a".repeat(40_000)
        );
        let (blob, _) = backup_seal_opaque(&plain, false).unwrap();
        assert!(blob.len() < plain.len() / 2, "backup should be compressed");

        let root = std::env::temp_dir().join(format!(
            "rustbird-backup-profile-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("Calendars")).unwrap();
        std::fs::create_dir_all(root.join("signatures")).unwrap();
        std::fs::create_dir_all(root.join("Mail")).unwrap();
        std::fs::write(root.join("Calendars").join("default.ics"), b"CAL").unwrap();
        std::fs::write(root.join("signatures").join("sig.png"), b"PNG").unwrap();
        std::fs::write(root.join("searches.json"), b"[]").unwrap();
        std::fs::write(root.join("settings.json"), b"{}").unwrap();
        std::fs::write(root.join("gloda.sqlite3"), b"index").unwrap();
        std::fs::write(root.join("Mail").join("Inbox.parquet"), b"mail").unwrap();
        let files = collect_profile_files(&root);
        assert!(files.contains_key("Calendars/default.ics"));
        assert!(files.contains_key("signatures/sig.png"));
        assert!(files.contains_key("searches.json"));
        assert!(!files.contains_key("settings.json"));
        assert!(!files.contains_key("Mail/Inbox.parquet"));
        assert!(!files.contains_key("gloda.sqlite3"));

        let dest = root.join("restored");
        std::fs::create_dir_all(&dest).unwrap();
        let restore_val = serde_json::Value::Object(files);
        assert_eq!(restore_profile_files(&dest, &restore_val).unwrap(), 3);
        assert_eq!(
            std::fs::read(dest.join("Calendars").join("default.ics")).unwrap(),
            b"CAL"
        );
        assert_eq!(
            std::fs::read(dest.join("signatures").join("sig.png")).unwrap(),
            b"PNG"
        );
        assert!(!dest.join("Mail").join("Inbox.parquet").exists());
        // Path traversal entries are ignored.
        let evil = serde_json::json!({ "../escape.txt": b64e(b"bad") });
        assert_eq!(restore_profile_files(&dest, &evil).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn opaque_backup_roundtrips() {
        let payload = r#"{"files":{"accounts.json":"[{\"email\":\"secret@example.com\"}]"},"passwords":{"MAIL_PW":"hunter2"}}"#;
        let (blob, key) = backup_seal_opaque(payload, false).unwrap();
        assert!(key.is_none());
        assert!(!blob.starts_with(b"{"));
        assert!(!blob.starts_with(b"rustbird"));
        assert!(!blob.windows(8).any(|w| w == b"rustbird"));
        assert!(!blob.windows(6).any(|w| w == b"format"));
        assert!(!blob.windows(7).any(|w| w == b"version"));
        assert!(backup_open_bytes(&blob, None).is_ok());
        let opened = backup_open_bytes(&blob, None).unwrap();
        assert_eq!(opened["passwords"]["MAIL_PW"], "hunter2");

        let (blob, key) = backup_seal_opaque(payload, true).unwrap();
        let key = key.unwrap();
        assert_eq!(key.len(), 64);
        assert!(backup_open_bytes(&blob, None).is_err());
        assert!(backup_needs_key(&blob));
        let opened = backup_open_bytes(&blob, Some(&key)).unwrap();
        assert_eq!(
            opened["files"]["accounts.json"],
            "[{\"email\":\"secret@example.com\"}]"
        );
        let wrong = "00".repeat(32);
        assert!(backup_open_bytes(&blob, Some(&wrong)).is_err());
    }

    #[test]
    fn random_filenames_vary_in_content_and_length() {
        let mut seen = std::collections::HashSet::new();
        let mut lengths = std::collections::HashSet::new();
        for _ in 0..40 {
            let name = random_filename();
            assert!((8..=24).contains(&name.len()), "{name}");
            assert!(name.chars().all(|c| c.is_ascii_alphanumeric()), "{name}");
            assert!(!name.contains('.'));
            lengths.insert(name.len());
            assert!(seen.insert(name));
        }
        assert!(lengths.len() > 1, "lengths should vary");
    }

    #[test]
    fn legacy_standalone_and_separate_key_roundtrip() {
        let payload = r#"{"hello":"world"}"#;
        let sealed = backup_seal(payload, None).unwrap();
        assert!(sealed.contains("\"version\":3"));
        let opened = backup_open(&sealed, None).unwrap();
        assert_eq!(opened["hello"], "world");

        let (sealed, key) = backup_seal_separate(payload).unwrap();
        assert!(sealed.contains("\"version\":5"));
        assert!(backup_open(&sealed, None).is_err());
        let opened = backup_open(&sealed, Some(&key)).unwrap();
        assert_eq!(opened["hello"], "world");
        assert!(backup_open(&sealed, Some("deadbeef")).is_err());
    }

    #[test]
    fn legacy_password_backup_opens_with_same_password() {
        let sealed = backup_seal(r#"{"x":1}"#, Some("secret")).unwrap();
        assert!(sealed.contains("\"version\":4"));
        assert!(backup_open(&sealed, Some("wrong")).is_err());
        let opened = backup_open(&sealed, Some("secret")).unwrap();
        assert_eq!(opened["x"], 1);
    }
    #[test]
    fn rotate_saved_backup_rekeys_standalone_and_separate() {
        let payload = "{\"files\":{\"accounts.json\":\"{}\"},\"profile_files\":{}}";
        let (standalone, _) = backup_seal_opaque(payload, false).unwrap();
        let (rekeyed, key, separate) = rotate_saved_backup(&standalone, None, false).unwrap();
        assert!(!separate && key.is_none());
        let val = backup_open_bytes(&rekeyed, None).unwrap();
        assert!(val.get("files").is_some());

        let (sep, old_secret) = backup_seal_opaque(payload, true).unwrap();
        assert!(backup_needs_key(&sep));
        assert!(rotate_saved_backup(&sep, None, false).is_err());
        let (new_sep, new_key, separate) =
            rotate_saved_backup(&sep, old_secret.as_deref(), false).unwrap();
        assert!(separate);
        let new_key = new_key.unwrap();
        assert_ne!(old_secret.as_deref().unwrap(), new_key.as_str());
        assert!(backup_open_bytes(&new_sep, Some(&new_key)).is_ok());
        assert!(backup_open_bytes(&new_sep, old_secret.as_deref()).is_err());
    }

    #[test]
    fn backup_profile_files_decrypt_on_export_and_reencrypt_on_restore() {
        let base =
            std::env::temp_dir().join(format!("rustbird-backup-vault-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        let dest = base.join("dest");
        for (dir, master, dek) in [(&src, [1u8; 32], [2u8; 32]), (&dest, [3u8; 32], [4u8; 32])] {
            std::fs::create_dir_all(dir.join("Mail")).unwrap();
            std::fs::write(
                dir.join("Mail").join(".rustbird-key"),
                rustbird_core::secure::encode_key_file(&master, &dek),
            )
            .unwrap();
        }
        let searches = br#"[{"id":"s1","name":"Invoices"}]"#;
        secure::write_profile_bytes(&src, &src.join("searches.json"), searches, true).unwrap();
        std::fs::create_dir_all(src.join("signatures")).unwrap();
        secure::write_profile_bytes(
            &src,
            &src.join("signatures").join("sig.png"),
            b"PNGDATA",
            true,
        )
        .unwrap();
        let files = collect_profile_files(&src);
        // Export payload holds logical plaintext for portability; the backup
        // itself is sealed with its independent backup key.
        let searches_val = files.get("searches.json").and_then(|v| v.as_str()).unwrap();
        let decoded = b64d(searches_val).unwrap();
        assert_eq!(decoded, searches);
        assert_eq!(
            b64d(files.get("signatures/sig.png").unwrap().as_str().unwrap()).unwrap(),
            b"PNGDATA"
        );
        // Restoring into another profile encrypts the files with that profile's key.
        let val = serde_json::Value::Object(files);
        restore_profile_files(&dest, &val).unwrap();
        let raw = std::fs::read(dest.join("searches.json")).unwrap();
        assert!(secure::is_vault_data(&raw));
        assert!(!raw.windows(8).any(|w| w == b"Invoices"));
        assert_eq!(
            secure::read_profile_bytes(&dest, &dest.join("searches.json")).unwrap(),
            searches
        );
        let raw_png = std::fs::read(dest.join("signatures").join("sig.png")).unwrap();
        assert!(secure::is_vault_data(&raw_png));
        assert_eq!(
            secure::read_profile_bytes(&dest, &dest.join("signatures").join("sig.png")).unwrap(),
            b"PNGDATA"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
