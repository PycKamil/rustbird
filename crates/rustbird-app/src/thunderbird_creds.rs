// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Import a signed-in Thunderbird session: decrypt saved IMAP/POP3/SMTP
//! passwords and OAuth refresh tokens from Thunderbird's `logins.json`
//! using its local `key4.db` (empty Primary Password), then wire them into
//! the Rustbird profile without writing secrets to `accounts.json`.

use crate::accounts::account_auth_state;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes256;
use base64::Engine as _;
use ring::pbkdf2;
use rustbird_core::{Account, OAuthConfig, OAuthProvider, Profile};
use sha1::Sha1;
use sha2::{Digest, Sha384};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

const TB_GOOGLE_CLIENT_ID: &str =
    "406964657835-aq8lmia8j95dhl1a2bvharmfk3t1hgqj.apps.googleusercontent.com";
const TB_GOOGLE_SECRET_ENV: &str = "THUNDERBIRD_GOOGLE_OAUTH_SECRET";
const TB_GOOGLE_SECRET: &str = "kSmqreRr0qwBWJgbf5Y-PjSU";
const TB_MICROSOFT_CLIENT_ID: &str = "9e5f94bc-e8a4-4e73-b8be-63364c29d753";

const OID_PBES2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0d];
const OID_PBKDF2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0c];
const OID_AES256_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x2a];
const OID_3DES_CBC: &[u8] = &[
    0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x0c, 0x05, 0x01, 0x03,
];
const SDR_KEY_ID: [u8; 16] = [0xf8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01];

#[derive(Debug, Clone)]
pub struct ThunderbirdLogin {
    pub hostname: String,
    pub username: String,
    /// Decrypted password or OAuth refresh token (never logged).
    pub secret: String,
}

#[derive(Debug, Clone, Default)]
pub struct CredentialImportReport {
    pub profiles: usize,
    pub logins_seen: usize,
    pub passwords_imported: usize,
    pub oauth_tokens_imported: usize,
    pub accounts_updated: usize,
    pub errors: Vec<String>,
}

impl CredentialImportReport {
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.oauth_tokens_imported > 0 {
            parts.push(format!(
                "{} OAuth refresh token(s)",
                self.oauth_tokens_imported
            ));
        }
        if self.passwords_imported > 0 {
            parts.push(format!("{} saved password(s)", self.passwords_imported));
        }
        if self.accounts_updated > 0 {
            parts.push(format!("{} account(s) updated", self.accounts_updated));
        }
        if parts.is_empty() {
            if self.errors.is_empty() {
                "no matching Thunderbird credentials found".to_string()
            } else {
                format!("no credentials imported ({})", self.errors.join("; "))
            }
        } else {
            let mut out = parts.join(", ");
            if !self.errors.is_empty() {
                out.push_str(&format!(
                    " ({} warning(s): {})",
                    self.errors.len(),
                    self.errors[0]
                ));
            }
            out
        }
    }
}

enum Der<'a> {
    Seq(Vec<Der<'a>>),
    Octet(&'a [u8]),
    Int(u64),
    Oid(&'a [u8]),
    Other,
}

impl<'a> Der<'a> {
    fn as_seq(&self) -> Result<&[Der<'a>], String> {
        match self {
            Der::Seq(v) => Ok(v),
            _ => Err("DER: expected sequence".into()),
        }
    }
    fn as_octet(&self) -> Result<&'a [u8], String> {
        match self {
            Der::Octet(v) => Ok(v),
            _ => Err("DER: expected octet string".into()),
        }
    }
    fn as_int(&self) -> Result<u64, String> {
        match self {
            Der::Int(v) => Ok(*v),
            _ => Err("DER: expected integer".into()),
        }
    }
    fn as_oid(&self) -> Result<&'a [u8], String> {
        match self {
            Der::Oid(v) => Ok(v),
            _ => Err("DER: expected OID".into()),
        }
    }
}

fn parse_tlv(mut data: &[u8]) -> Result<(u8, &[u8], &[u8]), String> {
    if data.len() < 2 {
        return Err("DER: truncated".into());
    }
    let tag = data[0];
    let first = data[1] as usize;
    let (len, offset) = if first < 0x80 {
        (first, 2usize)
    } else {
        let n = first & 0x7f;
        if n == 0 || n > 4 || data.len() < 2 + n {
            return Err("DER: invalid length".into());
        }
        let mut len = 0usize;
        for b in &data[2..2 + n] {
            len = (len << 8) | *b as usize;
        }
        (len, 2 + n)
    };
    if data.len() < offset + len {
        return Err("DER: length out of bounds".into());
    }
    let value = &data[offset..offset + len];
    data = &data[offset + len..];
    Ok((tag, value, data))
}

fn parse_der(data: &[u8]) -> Result<(Der<'_>, &[u8]), String> {
    let (tag, value, rest) = parse_tlv(data)?;
    let node = match tag {
        0x30 => {
            let mut items = Vec::new();
            let mut cur = value;
            while !cur.is_empty() {
                let (item, next) = parse_der(cur)?;
                items.push(item);
                cur = next;
            }
            Der::Seq(items)
        }
        0x04 => Der::Octet(value),
        0x06 => Der::Oid(value),
        0x02 => {
            let mut n = 0u64;
            for b in value {
                n = (n << 8) | *b as u64;
            }
            Der::Int(n)
        }
        _ => Der::Other,
    };
    Ok((node, rest))
}

fn encode_octet_string(value: &[u8]) -> Vec<u8> {
    let mut out = vec![0x04];
    if value.len() < 0x80 {
        out.push(value.len() as u8);
    } else if value.len() <= 0xff {
        out.push(0x81);
        out.push(value.len() as u8);
    } else {
        out.push(0x82);
        out.push((value.len() >> 8) as u8);
        out.push((value.len() & 0xff) as u8);
    }
    out.extend_from_slice(value);
    out
}

fn aes_cbc_decrypt(key: &[u8], iv: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    if key.len() != 32 {
        return Err("unsupported AES key length".into());
    }
    if iv.len() != 16 {
        return Err("unsupported AES IV length".into());
    }
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err("invalid AES ciphertext length".into());
    }
    let cipher = Aes256::new(GenericArray::from_slice(key));
    let mut prev = [0u8; 16];
    prev.copy_from_slice(iv);
    let mut out = Vec::with_capacity(ciphertext.len());
    for chunk in ciphertext.as_chunks::<16>().0 {
        let mut block = GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        for i in 0..16 {
            out.push(block[i] ^ prev[i]);
        }
        prev.copy_from_slice(chunk);
    }
    let pad = *out.last().unwrap_or(&0) as usize;
    if pad == 0 || pad > 16 || pad > out.len() {
        return Err("invalid PKCS#7 padding".into());
    }
    if !out[out.len() - pad..].iter().all(|b| *b as usize == pad) {
        return Err("invalid PKCS#7 padding".into());
    }
    out.truncate(out.len() - pad);
    Ok(out)
}

/// Decrypt one PBES2-wrapped value from key4.db (metadata password check or
/// nssPrivate a11 key material).
fn decrypt_pbes2(
    global_salt: &[u8],
    master_password: &[u8],
    raw: &[u8],
) -> Result<Vec<u8>, String> {
    let (root, _) = parse_der(raw)?;
    let outer = root.as_seq()?;
    if outer.len() < 2 {
        return Err("DER: PBES2 structure too short".into());
    }
    let alg = outer[0].as_seq()?;
    if alg.len() < 2 || alg[0].as_oid()? != OID_PBES2 {
        return Err("unsupported key4.db PBE (only PBES2 is supported)".into());
    }
    let params = alg[1].as_seq()?;
    if params.len() < 2 {
        return Err("DER: PBES2 params too short".into());
    }
    let kdf = params[0].as_seq()?;
    if kdf[0].as_oid()? != OID_PBKDF2 {
        return Err("unsupported key4.db KDF".into());
    }
    let kdf_params = kdf[1].as_seq()?;
    let entry_salt = kdf_params[0].as_octet()?;
    let iterations = kdf_params[1].as_int()? as u32;
    let key_len = kdf_params[2].as_int()? as usize;
    let enc = params[1].as_seq()?;
    let cipher_oid = enc[0].as_oid()?;
    if cipher_oid != OID_AES256_CBC {
        if cipher_oid == OID_3DES_CBC {
            return Err("legacy 3DES Thunderbird key4.db is not supported; update Thunderbird once or use OAuth".into());
        }
        return Err("unsupported key4.db cipher".into());
    }
    let iv_body = enc[1].as_octet()?;
    let iv = if iv_body.len() == 16 {
        iv_body.to_vec()
    } else {
        encode_octet_string(iv_body)
    };
    let ciphertext = outer[1].as_octet()?;
    let mut seed_input = Vec::with_capacity(global_salt.len() + master_password.len());
    seed_input.extend_from_slice(global_salt);
    seed_input.extend_from_slice(master_password);
    let seed: Vec<u8> = if global_salt.len() == 48 {
        Sha384::digest(&seed_input).to_vec()
    } else {
        Sha1::digest(&seed_input).to_vec()
    };
    let rounds = NonZeroU32::new(iterations.max(1)).ok_or("bad iteration count")?;
    let mut key = vec![0u8; key_len.clamp(16, 64)];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        rounds,
        entry_salt,
        &seed,
        &mut key,
    );
    aes_cbc_decrypt(&key, &iv, ciphertext)
}

/// Extract the 32-byte SDR master key from key4.db (no Primary Password).
pub fn extract_key4_master_key(key4_db: &Path) -> Result<[u8; 32], String> {
    use rusqlite::{Connection, OpenFlags};
    let conn = Connection::open_with_flags(
        key4_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("cannot open key4.db: {e}"))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(2));
    let (global_salt, item2): (Vec<u8>, Vec<u8>) = conn
        .query_row(
            "SELECT item1, item2 FROM metaData WHERE id = 'password'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| format!("key4.db has no password metadata: {e}"))?;
    let check = decrypt_pbes2(&global_salt, b"", &item2).map_err(|e| {
        format!("Thunderbird Primary Password is set or key4.db cannot be unlocked: {e}")
    })?;
    if !check.starts_with(b"password-check") {
        return Err(
            "Thunderbird Primary Password is set; unlock/remove it or use OAuth sign-in".into(),
        );
    }
    let mut stmt = conn
        .prepare("SELECT a11, a102, a0 FROM nssPrivate WHERE a11 IS NOT NULL")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, Option<Vec<u8>>>(1)?,
                row.get::<_, Option<Vec<u8>>>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut legacy_found = false;
    for row in rows.flatten() {
        let (a11, a102, a0) = row;
        let right_id = a102
            .as_deref()
            .is_some_and(|id| id == SDR_KEY_ID.as_slice());
        let secret_class = a0.as_deref() == Some(&[0, 0, 0, 4][..]);
        if !right_id || !secret_class {
            continue;
        }
        match decrypt_pbes2(&global_salt, b"", &a11) {
            Ok(plain) if plain.len() == 32 => {
                let mut key = [0u8; 32];
                key.copy_from_slice(&plain);
                return Ok(key);
            }
            Ok(plain) if plain.len() == 24 => legacy_found = true,
            _ => {}
        }
    }
    if legacy_found {
        Err("Thunderbird profile uses legacy 3DES login encryption; open it in current Thunderbird first".into())
    } else {
        Err("no AES-256 login master key found in Thunderbird key4.db".into())
    }
}

/// Decrypt one SDR-encoded username/password field from logins.json.
pub fn decrypt_sdr_field(field_b64: &str, master_key: &[u8; 32]) -> Result<String, String> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(field_b64.trim())
        .map_err(|e| format!("bad login base64: {e}"))?;
    let (root, _) = parse_der(&raw)?;
    let parts = root.as_seq()?;
    if parts.len() < 3 {
        return Err("SDR structure too short".into());
    }
    let params = parts[1].as_seq()?;
    if params.len() < 2 {
        return Err("SDR params too short".into());
    }
    let oid = params[0].as_oid()?;
    let iv_body = params[1].as_octet()?;
    let ciphertext = parts[2].as_octet()?;
    if oid == OID_3DES_CBC {
        return Err("legacy 3DES login entry is not supported".into());
    }
    if oid != OID_AES256_CBC {
        return Err("unsupported login entry cipher".into());
    }
    let iv = if iv_body.len() == 16 {
        iv_body.to_vec()
    } else {
        encode_octet_string(iv_body)
    };
    let plain = aes_cbc_decrypt(master_key, &iv, ciphertext)?;
    String::from_utf8(plain).map_err(|_| "login field is not UTF-8".into())
}

/// Decrypt every entry in one Thunderbird profile's `logins.json`.
pub fn decrypt_thunderbird_profile(profile_root: &Path) -> Result<Vec<ThunderbirdLogin>, String> {
    let key4 = profile_root.join("key4.db");
    let logins_json = profile_root.join("logins.json");
    if !key4.is_file() || !logins_json.is_file() {
        return Err("profile has no key4.db/logins.json".into());
    }
    let master = extract_key4_master_key(&key4)?;
    let text = std::fs::read_to_string(&logins_json).map_err(|e| format!("logins.json: {e}"))?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("logins.json parse: {e}"))?;
    let mut out = Vec::new();
    for entry in value
        .get("logins")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let Some(hostname) = entry.get("hostname").and_then(|v| v.as_str()) else {
            continue;
        };
        let (Some(enc_user), Some(enc_pass)) = (
            entry.get("encryptedUsername").and_then(|v| v.as_str()),
            entry.get("encryptedPassword").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        if enc_user.is_empty() || enc_pass.is_empty() {
            continue;
        }
        let Ok(username) = decrypt_sdr_field(enc_user, &master) else {
            continue;
        };
        let Ok(secret) = decrypt_sdr_field(enc_pass, &master) else {
            continue;
        };
        if !secret.is_empty() {
            out.push(ThunderbirdLogin {
                hostname: hostname.to_string(),
                username,
                secret,
            });
        }
    }
    Ok(out)
}

fn split_login_host(hostname: &str) -> (String, String) {
    match hostname.split_once("://") {
        Some((scheme, host)) => (
            scheme.to_ascii_lowercase(),
            host.trim_end_matches('/').to_ascii_lowercase(),
        ),
        None => (String::new(), hostname.to_ascii_lowercase()),
    }
}

fn sanitize_env_part(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "ACCOUNT".to_string()
    } else {
        trimmed.chars().take(38).collect()
    }
}

pub fn account_oauth_provider(account: &Account) -> Option<OAuthProvider> {
    let mut hay = account.email.to_ascii_lowercase();
    for server in [&account.imap, &account.pop3, &account.smtp]
        .into_iter()
        .flatten()
    {
        hay.push(' ');
        hay.push_str(&server.host.to_ascii_lowercase());
    }
    if hay.contains("gmail.com") || hay.contains("googlemail.com") || hay.contains("google.com") {
        return Some(OAuthProvider::Google);
    }
    if hay.contains("outlook.")
        || hay.contains("office365.")
        || hay.contains("hotmail.")
        || hay.contains("live.com")
        || hay.contains("msn.com")
    {
        return Some(OAuthProvider::Microsoft);
    }
    None
}

fn issuer_provider(host: &str) -> Option<OAuthProvider> {
    if host.contains("accounts.google.com") || host.contains("google") {
        Some(OAuthProvider::Google)
    } else if host.contains("login.microsoftonline.com")
        || host.contains("microsoft")
        || host.contains("live.com")
    {
        Some(OAuthProvider::Microsoft)
    } else {
        None
    }
}

fn server_kind_name(kind: usize) -> &'static str {
    match kind {
        0 => "IMAP",
        1 => "POP3",
        _ => "SMTP",
    }
}

fn find_password_login<'a>(
    logins: &'a [ThunderbirdLogin],
    host: &str,
    usernames: &[&str],
) -> Option<&'a ThunderbirdLogin> {
    let host = host.to_ascii_lowercase();
    logins.iter().find(|l| {
        let (scheme, lhost) = split_login_host(&l.hostname);
        scheme != "oauth"
            && lhost == host
            && (usernames.is_empty()
                || usernames
                    .iter()
                    .any(|u| !u.is_empty() && l.username.eq_ignore_ascii_case(u)))
    })
}

/// Import Thunderbird saved passwords and OAuth refresh tokens into
/// `profile`/`.env`/`oauth.json`. When `overwrite` is false, existing
/// configured credentials are left alone.
pub fn import_credentials_from_roots(
    profile_dir: &Path,
    profile: &mut Profile,
    roots: &[PathBuf],
    overwrite: bool,
) -> CredentialImportReport {
    import_credentials_from_roots_filtered(profile_dir, profile, roots, overwrite, None)
}

fn import_credentials_from_roots_filtered(
    profile_dir: &Path,
    profile: &mut Profile,
    roots: &[PathBuf],
    overwrite: bool,
    only_account_id: Option<&str>,
) -> CredentialImportReport {
    crate::backup::load_profile_env(profile_dir);
    let mut report = CredentialImportReport::default();
    let mut logins: Vec<ThunderbirdLogin> = Vec::new();
    for root in roots {
        let root = if root.is_file() {
            root.parent().unwrap_or(root).to_path_buf()
        } else {
            root.clone()
        };
        match decrypt_thunderbird_profile(&root) {
            Ok(found) => {
                report.profiles += 1;
                report.logins_seen += found.len();
                for login in found {
                    if let Some(existing) = logins.iter_mut().find(|l| {
                        l.hostname.eq_ignore_ascii_case(&login.hostname)
                            && l.username.eq_ignore_ascii_case(&login.username)
                    }) {
                        *existing = login;
                    } else {
                        logins.push(login);
                    }
                }
            }
            Err(e) => {
                if root.join("logins.json").is_file() && root.join("key4.db").is_file() {
                    report.errors.push(format!("{}: {e}", root.display()));
                }
            }
        }
    }
    if logins.is_empty() {
        return report;
    }
    let mut env_updates: Vec<(String, String)> = Vec::new();
    let mut profile_changed = false;
    let mut accounts_updated = 0usize;

    for account in &mut profile.accounts {
        if let Some(id) = only_account_id {
            if account.id != id {
                continue;
            }
        }
        let mut touched = false;
        let provider = account_oauth_provider(account);
        let oauth_login = provider.and_then(|prov| {
            logins.iter().rev().find(|l| {
                let (scheme, host) = split_login_host(&l.hostname);
                scheme == "oauth"
                    && issuer_provider(&host) == Some(prov)
                    && l.username.eq_ignore_ascii_case(&account.email)
            })
        });
        if let Some(login) = oauth_login {
            let prov = issuer_provider(&split_login_host(&login.hostname).1)
                .unwrap_or(OAuthProvider::Microsoft);
            let client_id = match prov {
                OAuthProvider::Google => TB_GOOGLE_CLIENT_ID,
                OAuthProvider::Microsoft => TB_MICROSOFT_CLIENT_ID,
            };
            let secret_env = match prov {
                OAuthProvider::Google => TB_GOOGLE_SECRET_ENV,
                OAuthProvider::Microsoft => "",
            };
            let oauth_cfg = OAuthConfig {
                provider: prov,
                client_id: client_id.to_string(),
                client_secret_env: secret_env.to_string(),
            };
            let mut saved_any = false;
            for (kind, slot) in [
                (0usize, &mut account.imap),
                (1usize, &mut account.pop3),
                (2usize, &mut account.smtp),
            ] {
                let Some(server) = slot.as_mut() else {
                    continue;
                };
                if server.username.trim().is_empty() {
                    server.username = account.email.clone();
                }
                let should_fill = overwrite
                    || server.oauth.is_none()
                    || !rustbird_proto::oauth::has_stored_token(profile_dir, server);
                if should_fill {
                    server.oauth = Some(oauth_cfg.clone());
                    server.password_env = None;
                    server.password_keychain = None;
                    match rustbird_proto::oauth::save_refresh_token(
                        profile_dir,
                        server,
                        &login.secret,
                    ) {
                        Ok(()) => {
                            saved_any = true;
                            touched = true;
                        }
                        Err(e) => report.errors.push(format!(
                            "{} {}: saving OAuth token failed: {e}",
                            account.id,
                            server_kind_name(kind)
                        )),
                    }
                }
            }
            if saved_any {
                report.oauth_tokens_imported += 1;
                if prov == OAuthProvider::Google {
                    env_updates.push((
                        TB_GOOGLE_SECRET_ENV.to_string(),
                        TB_GOOGLE_SECRET.to_string(),
                    ));
                }
            }
        } else {
            for (kind, slot) in [
                (0usize, &mut account.imap),
                (1usize, &mut account.pop3),
                (2usize, &mut account.smtp),
            ] {
                let Some(server) = slot.as_mut() else {
                    continue;
                };
                if server.oauth.is_some() && !overwrite {
                    continue;
                }
                let usernames = [
                    server.username.as_str(),
                    account.email.as_str(),
                    account.id.as_str(),
                ];
                let Some(login) = find_password_login(&logins, &server.host, &usernames) else {
                    continue;
                };
                if !overwrite && server.password().is_some() {
                    continue;
                }
                let env_name = server
                    .password_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!(
                            "TB_PW_{}_{}",
                            sanitize_env_part(&account.id),
                            server_kind_name(kind)
                        )
                    });
                server.password_env = Some(env_name.clone());
                server.password_keychain = None;
                server.oauth = None;
                env_updates.push((env_name, login.secret.clone()));
                report.passwords_imported += 1;
                touched = true;
            }
        }
        if touched {
            accounts_updated += 1;
        }
    }

    if !env_updates.is_empty() {
        let mut merged: Vec<(String, String)> = Vec::new();
        for (k, v) in env_updates {
            if let Some(slot) = merged.iter_mut().find(|(ek, _)| ek == &k) {
                slot.1 = v;
            } else {
                merged.push((k, v));
            }
        }
        match crate::backup::write_profile_env(profile_dir, &merged) {
            Ok(()) => {
                crate::backup::load_profile_env(profile_dir);
                for (k, v) in &merged {
                    std::env::set_var(k, v);
                }
            }
            Err(e) => report
                .errors
                .push(format!("saving encrypted .env credentials failed: {e}")),
        }
    }
    if accounts_updated > 0 {
        profile_changed = true;
    }
    if profile_changed {
        if let Err(e) = profile.save(profile_dir) {
            report.errors.push(format!("saving profile failed: {e}"));
        }
    }
    report.accounts_updated = accounts_updated;
    report
}

/// Re-import credentials for one account from a signed-in Thunderbird
/// profile, overwriting Rustbird's saved copy. Returns the updated account
/// when a password or OAuth token was imported. Sync calls this after an
/// authentication failure so credentials updated in Thunderbird are adopted
/// automatically and the sync can retry without manual intervention.
pub fn refresh_account_credentials_from_thunderbird(
    profile_dir: &Path,
    account_id: &str,
) -> Option<Account> {
    let mut profile = Profile::load(profile_dir);
    if !profile.accounts.iter().any(|a| a.id == account_id) {
        return None;
    }
    let roots = rustbird_core::discover_thunderbird_profile_dirs();
    if roots.is_empty() {
        return None;
    }
    let report = import_credentials_from_roots_filtered(
        profile_dir,
        &mut profile,
        &roots,
        true,
        Some(account_id),
    );
    if report.passwords_imported == 0 && report.oauth_tokens_imported == 0 {
        return None;
    }
    profile.accounts.into_iter().find(|a| a.id == account_id)
}

/// Auto-import signed-in Thunderbird credentials at startup when any
/// account lacks usable credentials, without overwriting existing config.
pub fn auto_import_missing_credentials(
    profile_dir: &Path,
    profile: &mut Profile,
) -> CredentialImportReport {
    crate::backup::load_profile_env(profile_dir);
    if profile.accounts.is_empty() {
        return CredentialImportReport::default();
    }
    let missing = profile
        .accounts
        .iter()
        .any(|a| !account_auth_state(profile_dir, a).usable());
    if !missing {
        return CredentialImportReport::default();
    }
    let roots = rustbird_core::discover_thunderbird_profile_dirs();
    if roots.is_empty() {
        return CredentialImportReport::default();
    }
    import_credentials_from_roots(profile_dir, profile, &roots, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustbird_core::ServerConfig;

    fn der_len(len: usize) -> Vec<u8> {
        if len < 0x80 {
            vec![len as u8]
        } else {
            vec![0x81, len as u8]
        }
    }
    fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        out.extend(der_len(body.len()));
        out.extend_from_slice(body);
        out
    }
    fn der_seq(items: &[Vec<u8>]) -> Vec<u8> {
        let mut body = Vec::new();
        for item in items {
            body.extend_from_slice(item);
        }
        der_tlv(0x30, &body)
    }
    fn der_octet(data: &[u8]) -> Vec<u8> {
        der_tlv(0x04, data)
    }
    fn der_oid(oid: &[u8]) -> Vec<u8> {
        der_tlv(0x06, oid)
    }
    fn der_int(v: u64) -> Vec<u8> {
        let mut bytes = v.to_be_bytes().to_vec();
        while bytes.len() > 1 && bytes[0] == 0 {
            bytes.remove(0);
        }
        der_tlv(0x02, &bytes)
    }
    fn aes_cbc_encrypt(key: &[u8], iv: &[u8], plain: &[u8]) -> Vec<u8> {
        use aes::cipher::BlockEncrypt;
        let cipher = Aes256::new(GenericArray::from_slice(key));
        let pad = 16 - (plain.len() % 16);
        let mut data = plain.to_vec();
        data.extend(std::iter::repeat_n(pad as u8, pad));
        let mut prev = [0u8; 16];
        prev.copy_from_slice(iv);
        let mut out = Vec::new();
        for chunk in data.as_chunks::<16>().0 {
            let mut block = GenericArray::clone_from_slice(chunk);
            for i in 0..16 {
                block[i] ^= prev[i];
            }
            cipher.encrypt_block(&mut block);
            out.extend_from_slice(&block);
            prev.copy_from_slice(&block);
        }
        out
    }
    fn pbes2_wrap(global_salt: &[u8], plain: &[u8]) -> Vec<u8> {
        let entry_salt = [0x11u8; 32];
        let iv = [0x22u8; 14];
        let iterations = 1u64;
        let key_len = 32usize;
        let seed: Vec<u8> = if global_salt.len() == 48 {
            Sha384::digest([global_salt, &[] as &[u8]].concat()).to_vec()
        } else {
            Sha1::digest([global_salt, &[] as &[u8]].concat()).to_vec()
        };
        let mut key = vec![0u8; key_len];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            NonZeroU32::new(iterations as u32).unwrap(),
            &entry_salt,
            &seed,
            &mut key,
        );
        let mut full_iv = vec![0x04, 0x0e];
        full_iv.extend_from_slice(&iv);
        let ct = aes_cbc_encrypt(&key, &full_iv, plain);
        let kdf_params = der_seq(&[
            der_octet(&entry_salt),
            der_int(iterations),
            der_int(key_len as u64),
        ]);
        let kdf_alg = der_seq(&[der_oid(OID_PBKDF2), kdf_params]);
        let enc_alg = der_seq(&[der_oid(OID_AES256_CBC), der_octet(&iv)]);
        let params = der_seq(&[kdf_alg, enc_alg]);
        let alg = der_seq(&[der_oid(OID_PBES2), params]);
        der_seq(&[alg, der_octet(&ct)])
    }
    fn sdr_wrap(master: &[u8; 32], iv: &[u8; 16], plain: &[u8]) -> String {
        let ct = aes_cbc_encrypt(master, iv, plain);
        let inner = der_seq(&[
            der_octet(&SDR_KEY_ID),
            der_seq(&[der_oid(OID_AES256_CBC), der_octet(iv)]),
            der_octet(&ct),
        ]);
        base64::engine::general_purpose::STANDARD.encode(inner)
    }

    #[test]
    fn decrypts_synthetic_thunderbird_logins_and_imports_credentials() {
        let base = std::env::temp_dir().join(format!("rustbird-tb-creds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let tb = base.join("tbprofile");
        let rust_profile = base.join("rustprofile");
        std::fs::create_dir_all(&tb).unwrap();
        std::fs::create_dir_all(rust_profile.join("Mail")).unwrap();
        std::fs::write(
            rust_profile.join("Mail").join(".rustbird-key"),
            rustbird_core::secure::encode_key_file(&[9u8; 32], &[10u8; 32]),
        )
        .unwrap();
        let global_salt = [0x33u8; 20];
        let item2 = pbes2_wrap(&global_salt, b"password-check\x02\x02");
        let master = [0x44u8; 32];
        let a11 = pbes2_wrap(&global_salt, &master);
        let conn = rusqlite::Connection::open(tb.join("key4.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE metaData(id PRIMARY KEY, item1, item2);
             CREATE TABLE nssPrivate(id INTEGER PRIMARY KEY, a0, a11, a102);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO metaData(id, item1, item2) VALUES('password', ?1, ?2)",
            rusqlite::params![&global_salt[..], &item2],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO nssPrivate(id, a0, a11, a102) VALUES(1, ?1, ?2, ?3)",
            rusqlite::params![&[0u8, 0, 0, 4][..], &a11, &SDR_KEY_ID[..]],
        )
        .unwrap();
        drop(conn);
        let logins = serde_json::json!({
            "logins": [
                {
                    "hostname": "imap://imap.example.org",
                    "encryptedUsername": sdr_wrap(&master, &[5u8; 16], b"me@example.org"),
                    "encryptedPassword": sdr_wrap(&master, &[6u8; 16], b"hunter2-app-pass")
                },
                {
                    "hostname": "smtp://smtp.example.org",
                    "encryptedUsername": sdr_wrap(&master, &[7u8; 16], b"me@example.org"),
                    "encryptedPassword": sdr_wrap(&master, &[8u8; 16], b"hunter2-app-pass")
                },
                {
                    "hostname": "oauth://accounts.google.com",
                    "encryptedUsername": sdr_wrap(&master, &[9u8; 16], b"me@gmail.com"),
                    "encryptedPassword": sdr_wrap(&master, &[10u8; 16], b"1//refresh-token-value")
                }
            ]
        });
        std::fs::write(tb.join("logins.json"), logins.to_string()).unwrap();

        let decrypted = decrypt_thunderbird_profile(&tb).unwrap();
        assert_eq!(decrypted.len(), 3);
        assert!(decrypted.iter().any(|l| l.secret == "hunter2-app-pass"));

        let mut profile = Profile::default();
        profile.accounts.push(Account {
            id: "me".into(),
            name: "Me".into(),
            email: "me@example.org".into(),
            imap: Some(ServerConfig {
                host: "imap.example.org".into(),
                port: 993,
                security: rustbird_core::Security::Tls,
                username: "me@example.org".into(),
                password_env: Some("PW_ME_MAIL".into()),
                password_keychain: None,
                oauth: None,
            }),
            pop3: None,
            smtp: Some(ServerConfig {
                host: "smtp.example.org".into(),
                port: 465,
                security: rustbird_core::Security::Tls,
                username: "me@example.org".into(),
                password_env: None,
                password_keychain: None,
                oauth: None,
            }),
            signature: None,
            sync_exclude_folders: vec![],
            folder_prefix: None,
        });
        profile.accounts.push(Account {
            id: "gmail".into(),
            name: "Gmail".into(),
            email: "me@gmail.com".into(),
            imap: Some(ServerConfig {
                host: "imap.gmail.com".into(),
                port: 993,
                security: rustbird_core::Security::Tls,
                username: "me@gmail.com".into(),
                password_env: None,
                password_keychain: None,
                oauth: None,
            }),
            pop3: None,
            smtp: None,
            signature: None,
            sync_exclude_folders: vec![],
            folder_prefix: None,
        });
        let report = import_credentials_from_roots(
            &rust_profile,
            &mut profile,
            std::slice::from_ref(&tb),
            false,
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.passwords_imported, 2);
        assert_eq!(report.oauth_tokens_imported, 1);
        assert_eq!(
            profile.accounts[0]
                .imap
                .as_ref()
                .unwrap()
                .password_env
                .as_deref(),
            Some("PW_ME_MAIL")
        );
        assert_eq!(
            profile.accounts[0]
                .smtp
                .as_ref()
                .unwrap()
                .password_env
                .as_deref(),
            Some("TB_PW_ME_SMTP")
        );
        std::env::set_var("PW_ME_MAIL", "wrong");
        crate::backup::load_profile_env(&rust_profile);
        assert_eq!(
            profile.accounts[0]
                .imap
                .as_ref()
                .unwrap()
                .password()
                .as_deref(),
            Some("hunter2-app-pass")
        );
        let raw_env = std::fs::read(rust_profile.join(".env")).unwrap();
        assert!(rustbird_core::secure::is_vault_data(&raw_env));
        assert!(!raw_env.windows(7).any(|w| w == b"hunter2"));
        let gmail = profile.accounts[1].imap.as_ref().unwrap();
        assert_eq!(
            gmail.oauth.as_ref().unwrap().provider,
            OAuthProvider::Google
        );
        assert!(rustbird_proto::oauth::has_stored_token(
            &rust_profile,
            gmail
        ));
        let reloaded = Profile::load(&rust_profile);
        assert_eq!(reloaded.accounts.len(), 2);
        let _ = std::fs::remove_dir_all(&base);
    }
}
