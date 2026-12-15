// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! OAuth2 (XOAUTH2) for Google IMAP/POP3/SMTP, plus CalDAV.
//!
//! Flow (installed-app loopback, RFC 8252): start a listener on
//! 127.0.0.1:`<ephemeral>`, open the Google consent URL in the browser with
//! `access_type=offline&prompt=consent` (so a refresh token is always
//! issued), receive the redirect with `?code=…`, exchange the code at
//! `https://oauth2.googleapis.com/token`.
//!
//! Tokens are stored in `<profile>/oauth.json` (0600 on Unix):
//! key = `host:port:username`, value = refresh token + cached access
//! token with expiry. The client *secret* is read from the env var named
//! in `OAuthConfig::client_secret_env` (or a same-named entry in
//! `<profile>/.env`) and never persisted in the profile config.
//! No OAuth client ships with Rustbird: each user registers their own
//! Google OAuth client (Desktop app type) and supplies its ID/secret
//! via the environment — see `.env.example` at the repo root.

use crate::{ProtoError, ProtoResult};
use rustbird_core::ServerConfig;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

const GMAIL_SCOPE: &str =
    "https://mail.google.com/ https://www.googleapis.com/auth/calendar openid email";
const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_HOST: &str = "oauth2.googleapis.com";

/// Env var holding the user's own Google OAuth client ID
/// (a Google Cloud "Desktop app" OAuth client registered by the user).
const GOOGLE_OAUTH_CLIENT_ID_ENV: &str = "GOOGLE_OAUTH_CLIENT_ID";
/// Default env var holding the Google OAuth client secret.
pub const GOOGLE_OAUTH_SECRET_ENV: &str = "GOOGLE_OAUTH_SECRET";

fn b64url_nopad(data: &[u8]) -> String {
    // Local base64url (proto avoids a mime dependency).
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for ch in data.chunks(3) {
        let b = [ch[0], *ch.get(1).unwrap_or(&0), *ch.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        if ch.len() > 1 {
            out.push(T[(n >> 6) as usize & 63] as char);
        }
        if ch.len() > 2 {
            out.push(T[n as usize & 63] as char);
        }
    }
    out
}

/// PKCE verifier from OS randomness (43 chars, RFC 7636 minimum length).
fn pkce_verifier() -> String {
    let mut buf = [0u8; 32];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    if !filled {
        // Fallback mixer (still unique-timestamped); /dev/urandom should
        // exist on every supported platform, incl. Windows via Git Bash —
        // on native Windows this path is only a best-effort fallback.
        let seed = now_unix() as u64 ^ (std::process::id() as u64) << 32;
        let mut x = seed;
        for b in buf.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x & 0xff) as u8;
        }
    }
    b64url_nopad(&buf)
}

/// PKCE S256 challenge: base64url-nopad(SHA256(verifier)).
fn pkce_challenge(verifier: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(verifier.as_bytes());
    b64url_nopad(&digest)
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// SASL XOAUTH2 initial-response payload (before base64):
/// `user=<user>\x01auth=Bearer <token>\x01\x01`
pub(crate) fn xoauth2_sasl(user: &str, token: &str) -> String {
    format!("user={}\u{1}auth=Bearer {}\u{1}\u{1}", user, token)
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn form_encode(params: &[(String, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn build_auth_url(client_id: &str, redirect_uri: &str, pkce_challenge: &str) -> String {
    let params = [
        ("client_id".to_string(), client_id.to_string()),
        ("redirect_uri".to_string(), redirect_uri.to_string()),
        ("response_type".to_string(), "code".to_string()),
        ("scope".to_string(), GMAIL_SCOPE.to_string()),
        ("access_type".to_string(), "offline".to_string()),
        ("prompt".to_string(), "consent".to_string()),
        ("code_challenge".to_string(), pkce_challenge.to_string()),
        ("code_challenge_method".to_string(), "S256".to_string()),
    ];
    format!("{}?{}", AUTH_URL, form_encode(&params))
}

// ---------------------------------------------------------------- token store

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct TokenEntry {
    pub refresh_token: String,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub access_expires_at: i64,
}

impl TokenEntry {
    fn access_valid(&self, now: i64) -> Option<&str> {
        match &self.access_token {
            Some(t) if self.access_expires_at > now + 60 => Some(t),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct TokenStore {
    #[serde(default)]
    pub entries: HashMap<String, TokenEntry>,
}

fn store_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join("oauth.json")
}

fn key_for(cfg: &ServerConfig) -> String {
    format!("{}:{}:{}", cfg.host, cfg.port, cfg.username)
}

impl TokenStore {
    fn load(path: &Path) -> TokenStore {
        match std::fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
            Err(_) => TokenStore::default(),
        }
    }
    fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(self).unwrap_or_default();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(path)?;
            f.write_all(&bytes)?;
            Ok(())
        }
        #[cfg(not(unix))]
        std::fs::write(path, bytes)
    }
    pub fn put(&mut self, cfg: &ServerConfig, entry: TokenEntry) {
        self.entries.insert(key_for(cfg), entry);
    }
}

/// Persist tokens obtained from a completed loopback sign-in.
pub fn save_tokens(
    profile_dir: &Path,
    cfg: &ServerConfig,
    refresh: String,
    access: String,
    expires_at: i64,
) -> ProtoResult<()> {
    let path = store_path(profile_dir);
    let mut store = TokenStore::load(&path);
    store.put(
        cfg,
        TokenEntry {
            refresh_token: refresh,
            access_token: Some(access),
            access_expires_at: expires_at,
        },
    );
    store.save(&path).map_err(ProtoError::Io)?;
    Ok(())
}

fn resolve_secret_with<F: Fn(&str) -> Option<String>>(
    cfg: &ServerConfig,
    get: F,
) -> ProtoResult<String> {
    let oauth = cfg
        .oauth
        .as_ref()
        .ok_or_else(|| ProtoError::Protocol("server has no OAuth config".into()))?;
    get(&oauth.client_secret_env).filter(|v| !v.is_empty()).ok_or_else(|| {
        ProtoError::Auth(format!(
            "OAuth client secret env var {} is not set (export it, or put it in <profile>/.env — see .env.example)",
            oauth.client_secret_env
        ))
    })
}

/// Parse `KEY=VALUE` lines from a `.env` file body. Blank lines, `#`
/// comments and an optional `export ` prefix are handled; surrounding
/// matching quotes on values are stripped. No interpolation.
fn parse_env_str(contents: &str) -> Vec<(String, String)> {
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

fn dotenv_value(profile_dir: Option<&Path>, key: &str) -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = profile_dir {
        candidates.push(p.join(".env"));
    }
    candidates.push(PathBuf::from(".env"));
    for path in candidates {
        if let Ok(contents) = std::fs::read_to_string(&path) {
            if let Some((_, v)) = parse_env_str(&contents).into_iter().find(|(k, _)| k == key) {
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// Look up `key` in the process environment first, then in
/// `<profile>/.env` (if given) and `./.env`.
fn env_value(profile_dir: Option<&Path>, key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| dotenv_value(profile_dir, key))
}

/// The user's own Google OAuth client ID from `GOOGLE_OAUTH_CLIENT_ID`
/// (process env, else `<profile>/.env`, else `./.env`).
pub fn env_client_id(profile_dir: &Path) -> Option<String> {
    env_value(Some(profile_dir), GOOGLE_OAUTH_CLIENT_ID_ENV)
}

fn client_secret(cfg: &ServerConfig, profile_dir: Option<&Path>) -> ProtoResult<String> {
    resolve_secret_with(cfg, |k| env_value(profile_dir, k))
}

/// Resolve the OAuth client secret for `cfg`: the env var named in the
/// config (`env_value` lookup). Used by interactive sign-in flows.
pub fn resolve_client_secret(cfg: &ServerConfig, profile_dir: &Path) -> ProtoResult<String> {
    client_secret(cfg, Some(profile_dir))
}

/// Get a valid bearer token for `cfg`, refreshing if needed.
/// Errors with a sign-in hint when no refresh token exists yet.
pub fn bearer_token(cfg: &ServerConfig, profile_dir: &Path) -> ProtoResult<String> {
    let oauth = cfg
        .oauth
        .as_ref()
        .ok_or_else(|| ProtoError::Protocol("server has no OAuth config".into()))?;
    let path = store_path(profile_dir);
    let mut store = TokenStore::load(&path);
    let key = key_for(cfg);
    let now = now_unix();
    let entry = store.entries.get(&key).cloned().unwrap_or_default();
    if entry.refresh_token.is_empty() {
        return Err(ProtoError::Auth(format!(
            "no OAuth refresh token for {} — run `rustbird account oauth` (or Sign in with Google in the GUI) first",
            key
        )));
    }
    if let Some(tok) = entry.access_valid(now) {
        return Ok(tok.to_string());
    }
    let secret = client_secret(cfg, Some(profile_dir))?;
    let tokens = post_token(&[
        ("client_id".into(), oauth.client_id.clone()),
        ("client_secret".into(), secret),
        ("grant_type".into(), "refresh_token".into()),
        ("refresh_token".into(), entry.refresh_token.clone()),
    ])?;
    let expires_at = now + tokens.expires_in.max(0);
    let entry = store.entries.entry(key).or_default();
    entry.access_token = Some(tokens.access_token.clone());
    entry.access_expires_at = expires_at;
    store.save(&path).map_err(ProtoError::Io)?;
    Ok(tokens.access_token)
}

// ---------------------------------------------------------------- token endpoint

#[derive(Clone, Debug, Default, Deserialize)]
struct TokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: i64,
    #[serde(default)]
    pub id_token: Option<String>,
}

/// Extract the `email` claim from a Google ID token. The token arrives
/// directly from Google's TLS token endpoint during code exchange, so
/// the signature does not need re-verification for account setup; the
/// bearer token itself is what authenticates mail access.
fn email_from_id_token(id_token: &str) -> Option<String> {
    let payload = id_token.split('.').nth(1)?;
    let bytes = b64url_decode(payload)?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    v.get("email")
        .and_then(|e| e.as_str())
        .map(|s| s.to_string())
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    };
    let vals: Vec<u32> = s.bytes().filter_map(val).collect();
    let mut out = Vec::new();
    for chunk in vals.chunks(4) {
        let mut n: u32 = 0;
        for (i, v) in chunk.iter().enumerate() {
            n |= v << (18 - 6 * i);
        }
        match chunk.len() {
            4 => out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8]),
            3 => out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8]),
            2 => out.push((n >> 16) as u8),
            _ => {}
        }
    }
    Some(out)
}

fn parse_token_response(body: &str) -> Result<TokenResponse, String> {
    #[derive(Deserialize)]
    struct Raw {
        access_token: Option<String>,
        refresh_token: Option<String>,
        expires_in: Option<i64>,
        id_token: Option<String>,
        error: Option<String>,
        error_description: Option<String>,
    }
    let raw: Raw =
        serde_json::from_str(body).map_err(|e| format!("bad token response: {} ({})", e, body))?;
    if let Some(err) = raw.error {
        return Err(format!(
            "token error {}: {}",
            err,
            raw.error_description.unwrap_or_default()
        ));
    }
    Ok(TokenResponse {
        access_token: raw
            .access_token
            .ok_or("token response has no access_token")?,
        refresh_token: raw.refresh_token,
        expires_in: raw.expires_in.unwrap_or(3600),
        id_token: raw.id_token,
    })
}

/// POST a form to <https://oauth2.googleapis.com/token> over native-tls.
/// (Unit-tested at the parse layer; live transport needs network+certs.)
fn post_token(params: &[(String, String)]) -> ProtoResult<TokenResponse> {
    let body = form_encode(params);
    let connector = native_tls::TlsConnector::new().map_err(|e| ProtoError::Auth(e.to_string()))?;
    let tcp = std::net::TcpStream::connect((TOKEN_HOST, 443)).map_err(ProtoError::Io)?;
    let mut tls = connector
        .connect(TOKEN_HOST, tcp)
        .map_err(|e| ProtoError::Auth(e.to_string()))?;
    let req = format!(
        "POST /token HTTP/1.1\r\nHost: {}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        TOKEN_HOST,
        body.len(),
        body
    );
    tls.write_all(req.as_bytes()).map_err(ProtoError::Io)?;
    let mut raw = Vec::new();
    tls.read_to_end(&mut raw).map_err(ProtoError::Io)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = match text.split_once("\r\n\r\n") {
        Some((h, b)) => (h.to_string(), b.to_string()),
        None => return Err(ProtoError::Protocol("malformed HTTPS response".into())),
    };
    let status: u32 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let decoded = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(&body)
    } else {
        body
    };
    let parsed = parse_token_response(&decoded).map_err(ProtoError::Auth)?;
    if status != 200 {
        return Err(ProtoError::Auth(format!("token endpoint HTTP {}", status)));
    }
    Ok(parsed)
}

fn decode_chunked(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(nl) = rest.find("\r\n") {
        let size = usize::from_str_radix(rest[..nl].trim().split(';').next().unwrap_or("0"), 16)
            .unwrap_or(0);
        if size == 0 {
            break;
        }
        let start = nl + 2;
        let end = (start + size).min(rest.len());
        out.push_str(&rest[start..end]);
        rest = &rest[end.min(rest.len())..];
        rest = rest.strip_prefix("\r\n").unwrap_or(rest);
    }
    out
}

// ---------------------------------------------------------------- loopback flow

fn open_browser(url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Result of a completed loopback sign-in.
#[derive(Clone, Debug)]
pub struct LoopbackOutcome {
    pub refresh_token: String,
    pub access_token: String,
    pub expires_at: i64,
    /// Email from the ID token (`openid email` scope), when issued.
    pub email: Option<String>,
}

/// Full installed-app sign-in: browser consent → code → tokens.
/// `announce_url` is called with the auth URL so callers (CLI/GUI) can
/// show it in case the browser did not open.
pub fn run_loopback_oauth<F: FnOnce(&str)>(
    client_id: &str,
    client_secret: &str,
    announce_url: F,
) -> Result<LoopbackOutcome, String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect_uri = format!("http://127.0.0.1:{}/", port);
    let verifier = pkce_verifier();
    let url = build_auth_url(client_id, &redirect_uri, &pkce_challenge(&verifier));
    announce_url(&url);
    open_browser(&url);
    let (mut conn, _) = listener.accept().map_err(|e| e.to_string())?;
    conn.set_read_timeout(Some(Duration::from_secs(600))).ok();
    let mut buf = vec![0u8; 8192];
    let n = conn.read(&mut buf).map_err(|e| e.to_string())?;
    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
    conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<html><body><h2>Rustbird signed in</h2><p>You can close this tab and return to Rustbird.</p></body></html>").ok();
    let _ = conn.flush();
    let first_line = req.lines().next().unwrap_or("");
    let query = first_line.split_whitespace().nth(1).unwrap_or("");
    let mut code: Option<String> = None;
    let mut error: Option<String> = None;
    for pair in query.split(['?', '&']) {
        if let Some(v) = pair.strip_prefix("code=") {
            code = Some(v.to_string());
        }
        if let Some(v) = pair.strip_prefix("error=") {
            error = Some(v.to_string());
        }
    }
    if let Some(e) = error {
        return Err(format!("Google sign-in declined or failed: {}", e));
    }
    let code = code.ok_or("no authorization code in redirect")?;
    // The redirect target is our own listener; code is URL-safe here, but
    // send it raw (Google codes are URL-safe) and decoded values via form.
    let tokens = post_token(&[
        ("client_id".into(), client_id.to_string()),
        ("client_secret".into(), client_secret.to_string()),
        ("grant_type".into(), "authorization_code".into()),
        ("code".into(), code),
        ("redirect_uri".into(), redirect_uri),
        ("code_verifier".into(), verifier),
    ])
    .map_err(|e| e.to_string())?;
    let refresh = tokens.refresh_token.clone().ok_or("Google did not return a refresh token (revoke prior access at myaccount.google.com/permissions and retry)")?;
    let email = tokens.id_token.as_deref().and_then(email_from_id_token);
    Ok(LoopbackOutcome {
        refresh_token: refresh,
        access_token: tokens.access_token,
        expires_at: now_unix() + tokens.expires_in.max(0),
        email,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sasl_format() {
        assert_eq!(
            xoauth2_sasl("alice@example.com", "tok123"),
            "user=alice@example.com\u{1}auth=Bearer tok123\u{1}\u{1}"
        );
    }

    #[test]
    fn auth_url_shape() {
        let url = build_auth_url("my-client", "http://127.0.0.1:53123/", "test-challenge_123");
        assert!(url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"));
        assert!(url.contains("client_id=my-client"));
        assert!(
            url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A53123%2F"),
            "{}",
            url
        );
        assert!(url.contains("scope=https%3A%2F%2Fmail.google.com%2F%20https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fcalendar%20openid%20email"), "{}", url);
        assert!(url.contains("access_type=offline"));
        assert!(url.contains("prompt=consent"));
        assert!(url.contains("code_challenge=test-challenge_123"), "{}", url);
        assert!(url.contains("code_challenge_method=S256"));
    }

    #[test]
    fn id_token_email_extraction() {
        let payload =
            b64url_nopad(br#"{"sub":"123","email":"me@gmail.com","email_verified":true}"#);
        let token = format!("{}.{}.sig", b64url_nopad(b"{\"alg\":\"RS256\"}"), payload);
        assert_eq!(email_from_id_token(&token).as_deref(), Some("me@gmail.com"));
        assert_eq!(email_from_id_token("not-a-jwt"), None);
        let no_email = format!("x.{}.y", b64url_nopad(b"{\"sub\":\"1\"}"));
        assert_eq!(email_from_id_token(&no_email), None);
    }

    #[test]
    fn pkce_rfc7636_vector() {
        // RFC 7636 Appendix B test vector.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let v = pkce_verifier();
        assert_eq!(v.len(), 43);
        assert!(v
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    }

    #[test]
    fn secret_from_env_only() {
        let mk_cfg = |cid: &str| ServerConfig {
            host: "imap.gmail.com".into(),
            port: 993,
            security: rustbird_core::Security::Tls,
            username: "me@gmail.com".into(),
            password_env: None,
            password_keychain: None,
            oauth: Some(rustbird_core::OAuthConfig {
                client_id: cid.into(),
                client_secret_env: "GOOGLE_OAUTH_SECRET".into(),
            }),
        };
        let env = |k: &str| {
            if k == "GOOGLE_OAUTH_SECRET" {
                Some("my-secret".to_string())
            } else {
                None
            }
        };
        assert_eq!(
            resolve_secret_with(&mk_cfg("own-client"), env).unwrap(),
            "my-secret"
        );
        // No env value: hard error, never a built-in fallback secret.
        let none = |_: &str| None;
        let err = resolve_secret_with(&mk_cfg("own-client"), none).unwrap_err();
        assert!(err.to_string().contains("GOOGLE_OAUTH_SECRET"), "{}", err);
    }

    #[test]
    fn dotenv_parse_and_lookup() {
        let parsed = parse_env_str(
            "# comment\n\nexport A=1\nB=\"two words\"\nC='x'\nD=\nnoequals\nE = spaced \n",
        );
        assert_eq!(
            parsed,
            vec![
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "two words".to_string()),
                ("C".to_string(), "x".to_string()),
                ("D".to_string(), String::new()),
                ("E".to_string(), "spaced".to_string()),
            ]
        );
        // <profile>/.env lookup with a unique key (not in the process env).
        let dir = std::env::temp_dir().join(format!("rustbird-dotenv-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(".env"),
            "RUSTBIRD_TEST_OAUTH_KEY_XYZ=from-dotenv\n",
        )
        .unwrap();
        assert_eq!(
            dotenv_value(Some(&dir), "RUSTBIRD_TEST_OAUTH_KEY_XYZ").as_deref(),
            Some("from-dotenv")
        );
        assert_eq!(
            dotenv_value(Some(&dir), "RUSTBIRD_TEST_OAUTH_KEY_MISSING"),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_response_parse() {
        let ok = parse_token_response(r#"{"access_token":"ya29.x","refresh_token":"1//r","expires_in":3599,"token_type":"Bearer"}"#).unwrap();
        assert_eq!(ok.access_token, "ya29.x");
        assert_eq!(ok.refresh_token.as_deref(), Some("1//r"));
        assert_eq!(ok.expires_in, 3599);
        let err = parse_token_response(
            r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#,
        );
        assert!(err.unwrap_err().contains("invalid_grant"));
    }

    #[test]
    fn chunked_decode() {
        assert_eq!(
            decode_chunked("5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"),
            "hello world"
        );
    }

    #[test]
    fn access_validity_window() {
        let e = TokenEntry {
            refresh_token: "r".into(),
            access_token: Some("t".into()),
            access_expires_at: 2000,
        };
        assert_eq!(e.access_valid(1900), Some("t"));
        assert_eq!(e.access_valid(1950), None); // within 60s skew
        assert_eq!(e.access_valid(3000), None);
        let e2 = TokenEntry::default();
        assert_eq!(e2.access_valid(0), None);
    }

    #[test]
    fn store_roundtrip_and_perms() {
        let path =
            std::env::temp_dir().join(format!("rustbird-oauth-test-{}.json", std::process::id()));
        let cfg = ServerConfig {
            host: "imap.gmail.com".into(),
            port: 993,
            security: rustbird_core::Security::Tls,
            username: "me@gmail.com".into(),
            password_env: None,
            password_keychain: None,
            oauth: Some(rustbird_core::OAuthConfig {
                client_id: "cid".into(),
                client_secret_env: "S".into(),
            }),
        };
        let mut store = TokenStore::default();
        store.put(
            &cfg,
            TokenEntry {
                refresh_token: "r1".into(),
                access_token: Some("a1".into()),
                access_expires_at: 42,
            },
        );
        store.save(&path).unwrap();
        let loaded = TokenStore::load(&path);
        let e = loaded.entries.get(&key_for(&cfg)).unwrap();
        assert_eq!(e.refresh_token, "r1");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "oauth.json must be 0600, got {:o}",
                mode & 0o777
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn form_encoding() {
        assert_eq!(percent_encode("a b:c/d"), "a%20b%3Ac%2Fd");
        assert_eq!(form_encode(&[("k".into(), "v v".into())]), "k=v%20v");
    }
}
