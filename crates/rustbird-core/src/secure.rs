// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Profile data encryption and store key-file helpers.
//!
//! Mail rows use a data-encryption key (DEK) wrapped by the profile master
//! key in `Mail/.rustbird-key`. The same DEK encrypts saved profile data
//! (accounts, settings, contacts, calendars, signatures, OAuth tokens and
//! `.env` credentials) with a versioned AES-256-GCM envelope
//! (`RBVAULT1\0`). Plaintext files remain readable, so existing profiles
//! and older backups upgrade transparently.

use ring::aead;
use ring::rand::{SecureRandom, SystemRandom};
use std::io;
use std::path::{Path, PathBuf};

pub const KEY_FILE_NAME: &str = ".rustbird-key";
const KEY_FILE_PREFIX: &str = "v2";
const DEK_MAGIC: &[u8] = b"RBDEK1\0";
pub const VAULT_MAGIC: &[u8] = b"RBVAULT1\0";

fn rand_nonce() -> io::Result<[u8; 12]> {
    let mut n = [0u8; 12];
    SystemRandom::new()
        .fill(&mut n)
        .map_err(|_| io::Error::other("OS secure random generator unavailable"))?;
    Ok(n)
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

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if text.len() % 2 != 0 || text.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    for chunk in text.as_bytes().chunks(2) {
        let hi = (chunk[0] as char).to_digit(16)?;
        let lo = (chunk[1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

fn hex_decode_32(text: &str) -> Option<[u8; 32]> {
    let bytes = hex_decode(text)?;
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Some(out)
}

/// Restrict a secret file to the current user (0600 on Unix; an explicit
/// ACL on Windows where `icacls` is available). Best effort: filesystems
/// without ACL support simply keep their defaults.
pub fn restrict_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "Administrators".into());
        let _ = std::process::Command::new("icacls")
            .arg(path)
            .args(["/inheritance:r"])
            .arg("/grant:r")
            .arg(format!("{}:F", user))
            .arg("/grant:r")
            .arg("SYSTEM:F")
            .arg("/Q")
            .creation_flags(0x0800_0000)
            .output();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
    }
}

fn seal(magic: &[u8], key: &[u8; 32], plain: &[u8]) -> io::Result<Vec<u8>> {
    let nonce_bytes = rand_nonce()?;
    let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, key)
        .map_err(|_| io::Error::other("cipher init failed"))?;
    let sealing = aead::LessSafeKey::new(unbound);
    let nonce = aead::Nonce::assume_unique_for_key(nonce_bytes);
    let mut in_out = plain.to_vec();
    sealing
        .seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut in_out)
        .map_err(|_| io::Error::other("encryption failed"))?;
    let mut out = Vec::with_capacity(magic.len() + 12 + in_out.len());
    out.extend_from_slice(magic);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&in_out);
    Ok(out)
}

fn open(magic: &[u8], key: &[u8; 32], data: &[u8]) -> io::Result<Vec<u8>> {
    if !data.starts_with(magic) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing encrypted envelope header",
        ));
    }
    let body = &data[magic.len()..];
    if body.len() < 12 + 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "encrypted data is truncated",
        ));
    }
    let mut nonce_bytes = [0u8; 12];
    nonce_bytes.copy_from_slice(&body[..12]);
    let mut in_out = body[12..].to_vec();
    let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, key)
        .map_err(|_| io::Error::other("cipher init failed"))?;
    let opening = aead::LessSafeKey::new(unbound);
    let nonce = aead::Nonce::assume_unique_for_key(nonce_bytes);
    let plain = opening
        .open_in_place(nonce, aead::Aad::empty(), &mut in_out)
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "encrypted data cannot be unlocked",
            )
        })?;
    Ok(plain.to_vec())
}

/// Seal a DEK under the profile master key.
pub fn wrap_dek(master: &[u8; 32], dek: &[u8; 32]) -> io::Result<Vec<u8>> {
    seal(DEK_MAGIC, master, dek)
}

/// Unwrap a DEK with the profile master key.
pub fn unwrap_dek(master: &[u8; 32], wrapped: &[u8]) -> io::Result<[u8; 32]> {
    let plain = open(DEK_MAGIC, master, wrapped)?;
    if plain.len() != 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unwrapped data key has the wrong length",
        ));
    }
    let mut dek = [0u8; 32];
    dek.copy_from_slice(&plain);
    Ok(dek)
}

/// Serialize a version-2 key file: master key plus the master-wrapped DEK.
pub fn encode_key_file(master: &[u8; 32], dek: &[u8; 32]) -> String {
    let wrapped = wrap_dek(master, dek).expect("OS random generator failed");
    format!(
        "{} {} {}\n",
        KEY_FILE_PREFIX,
        hex_encode(master),
        hex_encode(&wrapped)
    )
}

/// Parse a v2 key file or a legacy 64-hex key file. Legacy files return
/// `(legacy_key, legacy_key)` because the old single key encrypted rows
/// directly; the store upgrades them to v2 with the same data key.
pub fn decode_key_file(bytes: &[u8]) -> Option<([u8; 32], [u8; 32])> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    if let Some(rest) = text.strip_prefix(KEY_FILE_PREFIX) {
        let mut parts = rest.split_whitespace();
        let master = hex_decode_32(parts.next()?)?;
        let wrapped = hex_decode(parts.next()?)?;
        let dek = unwrap_dek(&master, &wrapped).ok()?;
        return Some((master, dek));
    }
    let key = hex_decode_32(text)?;
    Some((key, key))
}

/// Path of the store key file for a profile directory.
pub fn profile_key_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join("Mail").join(KEY_FILE_NAME)
}

/// Current data-encryption key of a profile, if its key file exists.
pub fn profile_dek(profile_dir: &Path) -> Option<[u8; 32]> {
    let bytes = std::fs::read(profile_key_path(profile_dir)).ok()?;
    decode_key_file(&bytes).map(|(_, dek)| dek)
}

/// Whether `data` is an encrypted profile-file envelope.
pub fn is_vault_data(data: &[u8]) -> bool {
    data.starts_with(VAULT_MAGIC)
}

/// Encrypt arbitrary profile bytes with the profile data key.
pub fn seal_vault(dek: &[u8; 32], plain: &[u8]) -> io::Result<Vec<u8>> {
    seal(VAULT_MAGIC, dek, plain)
}

/// Decrypt an encrypted profile-file envelope.
pub fn open_vault(dek: &[u8; 32], data: &[u8]) -> io::Result<Vec<u8>> {
    open(VAULT_MAGIC, dek, data)
}

/// Read a profile file, transparently decrypting vault envelopes and
/// accepting legacy plaintext files.
pub fn read_profile_bytes(profile_dir: &Path, path: &Path) -> io::Result<Vec<u8>> {
    let data = std::fs::read(path)?;
    if !is_vault_data(&data) {
        return Ok(data);
    }
    let dek = profile_dek(profile_dir).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "profile file is encrypted but the profile key is missing",
        )
    })?;
    open_vault(&dek, &data)
}

/// Atomically write a profile file, encrypting it when a profile data key
/// exists (or when `encrypt` is requested and a key is available).
pub fn write_profile_bytes(
    profile_dir: &Path,
    path: &Path,
    bytes: &[u8],
    encrypt: bool,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let data = if encrypt {
        if let Some(dek) = profile_dek(profile_dir) {
            seal_vault(&dek, bytes)?
        } else {
            bytes.to_vec()
        }
    } else {
        bytes.to_vec()
    };
    std::fs::create_dir_all(profile_dir)?;
    crate::write_atomic(path, &data)?;
    restrict_file_permissions(path);
    Ok(())
}

/// One-time transparent upgrade: encrypt legacy plaintext saved profile
/// data with the profile data key. Existing encrypted files are untouched,
/// and profiles without a store key are left as-is.
pub fn encrypt_known_profile_files(profile_dir: &Path) {
    if profile_dek(profile_dir).is_none() {
        return;
    }
    fn upgrade(profile_dir: &Path, path: &Path) {
        if !path.is_file() {
            return;
        }
        let Ok(bytes) = read_profile_bytes(profile_dir, path) else {
            return;
        };
        if is_vault_data(&bytes) {
            return;
        }
        let _ = write_profile_bytes(profile_dir, path, &bytes, true);
    }
    fn upgrade_dir(profile_dir: &Path, dir: &Path) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                upgrade_dir(profile_dir, &path);
            } else {
                upgrade(profile_dir, &path);
            }
        }
    }
    for name in [
        "accounts.json",
        "settings.json",
        "addressbook.json",
        "templates.json",
        "searches.json",
        "tags.json",
        "filters.json",
        "spam.json",
        "invites.json",
        "oauth.json",
        "signatures.json",
        ".env",
        "Mail/message-tags.json",
    ] {
        upgrade(profile_dir, &profile_dir.join(name));
    }
    for dir in ["Calendars", "signatures"] {
        upgrade_dir(profile_dir, &profile_dir.join(dir));
    }
}

/// Absolute path for a path given relative to `profile_dir` (or absolute).
pub fn profile_path(profile_dir: &Path, rel: &Path) -> PathBuf {
    if rel.is_absolute() {
        rel.to_path_buf()
    } else {
        profile_dir.join(rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_file_roundtrip_and_legacy() {
        let master = [7u8; 32];
        let dek = [9u8; 32];
        let text = encode_key_file(&master, &dek);
        let (m, d) = decode_key_file(text.as_bytes()).unwrap();
        assert_eq!(m, master);
        assert_eq!(d, dek);
        let legacy = format!("{}\n", hex_encode(&dek));
        let (m2, d2) = decode_key_file(legacy.as_bytes()).unwrap();
        assert_eq!(m2, dek);
        assert_eq!(d2, dek);
    }

    #[test]
    fn vault_roundtrip_and_plaintext_compat() {
        let dir = std::env::temp_dir().join(format!("rustbird-vault-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Mail")).unwrap();
        let master = [1u8; 32];
        let dek = [2u8; 32];
        std::fs::write(
            dir.join("Mail").join(KEY_FILE_NAME),
            encode_key_file(&master, &dek),
        )
        .unwrap();
        let path = dir.join("accounts.json");
        let plain = br#"{"accounts":[]}"#;
        write_profile_bytes(&dir, &path, plain, true).unwrap();
        let raw = std::fs::read(&path).unwrap();
        assert!(is_vault_data(&raw));
        assert!(!raw.windows(7).any(|w| w == b"accounts"));
        assert_eq!(read_profile_bytes(&dir, &path).unwrap(), plain);
        // Legacy plaintext stays readable.
        std::fs::write(&path, plain).unwrap();
        assert_eq!(read_profile_bytes(&dir, &path).unwrap(), plain);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn profile_files_encrypt_and_legacy_plaintext_upgrades() {
        let dir =
            std::env::temp_dir().join(format!("rustbird-vault-profile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Mail")).unwrap();
        std::fs::write(
            dir.join("Mail").join(KEY_FILE_NAME),
            encode_key_file(&[5u8; 32], &[6u8; 32]),
        )
        .unwrap();
        std::fs::write(dir.join("accounts.json"), br#"{"accounts":[]}"#).unwrap();
        std::fs::write(dir.join("settings.json"), br#"{"theme":"dark"}"#).unwrap();
        encrypt_known_profile_files(&dir);
        for name in ["accounts.json", "settings.json"] {
            let raw = std::fs::read(dir.join(name)).unwrap();
            assert!(is_vault_data(&raw), "{name} should be encrypted");
            assert!(!String::from_utf8_lossy(&raw).contains("accounts"));
        }
        let p = crate::Profile::load(&dir);
        assert!(p.accounts.is_empty());
        let mut p = crate::Profile::default();
        p.accounts.push(crate::Account {
            id: "a".into(),
            name: "A".into(),
            email: "a@example.com".into(),
            imap: None,
            pop3: None,
            smtp: None,
            signature: None,
            sync_exclude_folders: Vec::new(),
            folder_prefix: None,
        });
        p.save(&dir).unwrap();
        let loaded = crate::Profile::load(&dir);
        assert_eq!(loaded.accounts.len(), 1);
        assert_eq!(loaded.accounts[0].email, "a@example.com");
        let raw = std::fs::read(dir.join("accounts.json")).unwrap();
        assert!(!raw.windows(13).any(|w| w == b"a@example.com"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
