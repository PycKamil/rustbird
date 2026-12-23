// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! OAuth2 (XOAUTH2) for IMAP/POP3/SMTP — Google (plus CalDAV) and
//! Microsoft 365 / Outlook.com.
//!
//! Flow (installed-app loopback, RFC 8252, PKCE): start a listener on
//! the loopback interface at an ephemeral port, open the provider's
//! consent URL in the browser, receive the redirect with `?code=…`, and
//! exchange the code at the provider's token endpoint.
//!
//! * Google: `access_type=offline&prompt=consent` so a refresh token is
//!   always issued; the client is a confidential "Desktop app" client
//!   (secret required).
//! * Microsoft: Entra ID v2 `common` tenant (personal + work/school
//!   accounts), `offline_access` scope for the refresh token. The client
//!   is a *public* client — no secret is sent. Redirect URI is
//!   `http://localhost:<port>/` (register `http://localhost` under
//!   "Mobile and desktop applications"; Entra ignores the port).
//!   Microsoft rotates refresh tokens, so every refresh persists the new
//!   one.
//!
//! Tokens are stored in `<profile>/oauth.json` (0600 on Unix):
//! key = `host:port:username`, value = refresh token + cached access
//! token with expiry. The client *secret* is read from the env var named
//! in `OAuthConfig::client_secret_env` (or a same-named entry in
//! `<profile>/.env`) and never persisted in the profile config.
//! No Google OAuth client ships with Rustbird: each user registers their
//! own Google OAuth client (Desktop app type) and supplies its ID/secret
//! via the environment — see `.env.example` at the repo root. A
//! Microsoft client ID can be baked in at build time
//! (`RUSTBIRD_MICROSOFT_CLIENT_ID`) or supplied via
//! `MICROSOFT_OAUTH_CLIENT_ID` in the env / `<profile>/.env`.

use crate::{ProtoError, ProtoResult};
use rustbird_core::{OAuthProvider, ServerConfig};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

const GMAIL_SCOPE: &str =
    "https://mail.google.com/ https://www.googleapis.com/auth/calendar openid email";
const MICROSOFT_SCOPE: &str = "https://outlook.office.com/IMAP.AccessAsUser.All \
     https://outlook.office.com/POP.AccessAsUser.All \
     https://outlook.office.com/SMTP.Send offline_access openid email";

/// Per-provider OAuth endpoints and parameters.
struct Endpoints {
    auth_url: &'static str,
    token_host: &'static str,
    token_path: &'static str,
    scope: &'static str,
    /// Extra authorization-request parameters.
    extra_auth: &'static [(&'static str, &'static str)],
    /// Host used in the loopback redirect URI.
    redirect_host: &'static str,
}

fn endpoints(p: OAuthProvider) -> Endpoints {
    match p {
        OAuthProvider::Google => Endpoints {
            auth_url: "https://accounts.google.com/o/oauth2/v2/auth",
            token_host: "oauth2.googleapis.com",
            token_path: "/token",
            scope: GMAIL_SCOPE,
            extra_auth: &[("access_type", "offline"), ("prompt", "consent")],
            redirect_host: "127.0.0.1",
        },
        OAuthProvider::Microsoft => Endpoints {
            auth_url: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
            token_host: "login.microsoftonline.com",
            token_path: "/common/oauth2/v2.0/token",
            scope: MICROSOFT_SCOPE,
            extra_auth: &[("prompt", "select_account")],
            // Entra accepts any port on `http://localhost` for public
            // clients; the listener serves both 127.0.0.1 and ::1.
            redirect_host: "localhost",
        },
    }
}

/// Env var holding the user's own Google OAuth client ID
/// (a Google Cloud "Desktop app" OAuth client registered by the user).
const GOOGLE_OAUTH_CLIENT_ID_ENV: &str = "GOOGLE_OAUTH_CLIENT_ID";
/// Default env var holding the Google OAuth client secret.
pub const GOOGLE_OAUTH_SECRET_ENV: &str = "GOOGLE_OAUTH_SECRET";
/// Env var overriding the Microsoft (Entra ID) application (client) ID.
const MICROSOFT_OAUTH_CLIENT_ID_ENV: &str = "MICROSOFT_OAUTH_CLIENT_ID";
/// Microsoft client ID baked in at build time, if the builder set
/// `RUSTBIRD_MICROSOFT_CLIENT_ID` (a public client: an ID, not a secret).
const BUILTIN_MICROSOFT_CLIENT_ID: Option<&str> = option_env!("RUSTBIRD_MICROSOFT_CLIENT_ID");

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
fn pkce_verifier() -> Result<String, String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut buf = [0u8; 32];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| "OS secure random generator unavailable".to_string())?;
    Ok(b64url_nopad(&buf))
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

fn build_auth_url(
    provider: OAuthProvider,
    client_id: &str,
    redirect_uri: &str,
    pkce_challenge: &str,
    login_hint: Option<&str>,
) -> String {
    let ep = endpoints(provider);
    let mut params = vec![
        ("client_id".to_string(), client_id.to_string()),
        ("redirect_uri".to_string(), redirect_uri.to_string()),
        ("response_type".to_string(), "code".to_string()),
        ("scope".to_string(), ep.scope.to_string()),
    ];
    for (k, v) in ep.extra_auth {
        params.push((k.to_string(), v.to_string()));
    }
    params.push(("code_challenge".to_string(), pkce_challenge.to_string()));
    params.push(("code_challenge_method".to_string(), "S256".to_string()));
    if let Some(h) = login_hint.map(str::trim).filter(|h| h.contains('@')) {
        params.push(("login_hint".to_string(), h.to_string()));
    }
    format!("{}?{}", ep.auth_url, form_encode(&params))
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
        let profile = path.parent().unwrap_or_else(|| Path::new("."));
        match rustbird_core::secure::read_profile_bytes(profile, path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
            Err(_) => TokenStore::default(),
        }
    }
    fn save(&self, path: &Path) -> std::io::Result<()> {
        let profile = path.parent().unwrap_or_else(|| Path::new("."));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(self).unwrap_or_default();
        rustbird_core::secure::write_profile_bytes(profile, path, &bytes, true)
    }
    pub fn put(&mut self, cfg: &ServerConfig, entry: TokenEntry) {
        self.entries.insert(key_for(cfg), entry);
    }
}

/// Import/overwrite only the refresh token for `cfg` (used when adopting a
/// sign-in session from another client); any cached access token is cleared
/// so the next use refreshes with this token.
pub fn save_refresh_token(
    profile_dir: &Path,
    cfg: &ServerConfig,
    refresh_token: &str,
) -> ProtoResult<()> {
    let path = store_path(profile_dir);
    let mut store = TokenStore::load(&path);
    store.entries.insert(
        key_for(cfg),
        TokenEntry {
            refresh_token: refresh_token.to_string(),
            access_token: None,
            access_expires_at: 0,
        },
    );
    store.save(&path).map_err(ProtoError::Io)
}

/// Whether a usable stored OAuth token exists for `cfg` (without refreshing).
pub fn has_stored_token(profile_dir: &Path, cfg: &ServerConfig) -> bool {
    let store = TokenStore::load(&store_path(profile_dir));
    store
        .entries
        .get(&key_for(cfg))
        .is_some_and(|e| !e.refresh_token.is_empty() || e.access_token.is_some())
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

/// Resolve the client secret. `Ok(None)` = public client (Microsoft
/// with no secret env var configured). Google always needs a secret; a
/// named-but-unset env var is an error for every provider.
fn resolve_secret_with<F: Fn(&str) -> Option<String>>(
    cfg: &ServerConfig,
    get: F,
) -> ProtoResult<Option<String>> {
    let oauth = cfg
        .oauth
        .as_ref()
        .ok_or_else(|| ProtoError::Protocol("server has no OAuth config".into()))?;
    let var = oauth.client_secret_env.trim();
    if var.is_empty() {
        return match oauth.provider {
            OAuthProvider::Microsoft => Ok(None),
            OAuthProvider::Google => Err(ProtoError::Auth(format!(
                "Google OAuth needs a client secret: set {} (env or <profile>/.env — see .env.example)",
                GOOGLE_OAUTH_SECRET_ENV
            ))),
        };
    }
    get(var).filter(|v| !v.is_empty()).map(Some).ok_or_else(|| {
        ProtoError::Auth(format!(
            "OAuth client secret env var {} is not set (export it, or put it in <profile>/.env — see .env.example)",
            var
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
        let text = match profile_dir {
            Some(p) if path == p.join(".env") => {
                rustbird_core::secure::read_profile_bytes(p, &path)
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok())
            }
            _ => std::fs::read_to_string(&path).ok(),
        };
        if let Some(contents) = text {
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

/// Default client ID for `provider`: Google → `GOOGLE_OAUTH_CLIENT_ID`;
/// Microsoft → `MICROSOFT_OAUTH_CLIENT_ID` (env / `.env`), else the ID
/// baked in at build time.
pub fn default_client_id(provider: OAuthProvider, profile_dir: &Path) -> Option<String> {
    match provider {
        OAuthProvider::Google => env_client_id(profile_dir),
        OAuthProvider::Microsoft => env_value(Some(profile_dir), MICROSOFT_OAUTH_CLIENT_ID_ENV)
            .or_else(|| {
                BUILTIN_MICROSOFT_CLIENT_ID
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            }),
    }
}

/// Default secret env var name for `provider` (empty = public client).
pub fn default_secret_env(provider: OAuthProvider) -> &'static str {
    match provider {
        OAuthProvider::Google => GOOGLE_OAUTH_SECRET_ENV,
        OAuthProvider::Microsoft => "",
    }
}

/// Hint for the "no client ID" error, per provider.
pub fn missing_client_id_hint(provider: OAuthProvider) -> &'static str {
    match provider {
        OAuthProvider::Google => "no Google OAuth client ID: set GOOGLE_OAUTH_CLIENT_ID in the env / <profile>/.env (your own Google Desktop OAuth client; see .env.example)",
        OAuthProvider::Microsoft => "no Microsoft OAuth client ID: this build has none built in; set MICROSOFT_OAUTH_CLIENT_ID in the env / <profile>/.env (an Entra ID app registration, public client, redirect URI http://localhost; see .env.example)",
    }
}

fn client_secret(cfg: &ServerConfig, profile_dir: Option<&Path>) -> ProtoResult<Option<String>> {
    resolve_secret_with(cfg, |k| env_value(profile_dir, k))
}

/// Resolve the OAuth client secret for `cfg`: the env var named in the
/// config (`env_value` lookup); `None` for a public client. Used by
/// interactive sign-in flows.
pub fn resolve_client_secret(
    cfg: &ServerConfig,
    profile_dir: &Path,
) -> ProtoResult<Option<String>> {
    client_secret(cfg, Some(profile_dir))
}

/// Get a valid bearer token for `cfg`, refreshing if needed.
/// Errors with a sign-in hint when no refresh token exists yet.
pub fn bearer_token(cfg: &ServerConfig, profile_dir: &Path) -> ProtoResult<String> {
    bearer_token_inner(cfg, profile_dir, false)
}

/// Force a refresh-token exchange, ignoring any cached access token.
/// Used when a mail server rejects a cached token before its recorded
/// expiry (revoked, password changed, or conditional-access reset).
pub fn refresh_bearer_token(cfg: &ServerConfig, profile_dir: &Path) -> ProtoResult<String> {
    bearer_token_inner(cfg, profile_dir, true)
}

fn bearer_token_inner(
    cfg: &ServerConfig,
    profile_dir: &Path,
    force_refresh: bool,
) -> ProtoResult<String> {
    let oauth = cfg
        .oauth
        .as_ref()
        .ok_or_else(|| ProtoError::Protocol("server has no OAuth config".into()))?;
    let path = store_path(profile_dir);
    let mut store = TokenStore::load(&path);
    let key = key_for(cfg);
    let now = now_unix();
    let entry = store.entries.get(&key).cloned().unwrap_or_default();
    if !force_refresh {
        if let Some(tok) = entry.access_valid(now) {
            return Ok(tok.to_string());
        }
    }
    if entry.refresh_token.is_empty() {
        return Err(ProtoError::Auth(format!(
            "no OAuth refresh token for {} — run `rustbird account oauth` (or Sign in with {} in the GUI) first",
            key,
            oauth.provider.label()
        )));
    }
    let secret = client_secret(cfg, Some(profile_dir))?;
    let mut params: Vec<(String, String)> = vec![
        ("client_id".into(), oauth.client_id.clone()),
        ("grant_type".into(), "refresh_token".into()),
        ("refresh_token".into(), entry.refresh_token.clone()),
    ];
    if let Some(s) = secret {
        params.push(("client_secret".into(), s));
    }
    // Microsoft refresh tokens are bound to the scopes originally granted
    // (for imported Thunderbird sessions: IMAP/POP/SMTP + offline_access).
    // Re-requesting our full authorize scope here can include scopes the
    // original consent did not grant, which fails with AADSTS70000. Omitting
    // `scope` lets the v2 endpoint issue an access token for the original
    // grant, matching Thunderbird's own refresh behavior.
    let tokens = post_token(oauth.provider, &params).map_err(|e| match e {
        ProtoError::Auth(m) if m.contains("invalid_grant") => ProtoError::Auth(format!(
            "{} — the sign-in for {} expired or was revoked; sign in with {} again",
            m,
            key,
            oauth.provider.label()
        )),
        other => other,
    })?;
    let updated = apply_refresh(&entry, &tokens, now);
    store.entries.insert(key, updated);
    store.save(&path).map_err(ProtoError::Io)?;
    Ok(tokens.access_token)
}

/// Merge a refresh response into a stored entry. Providers that rotate
/// refresh tokens (Microsoft) return a new one that must replace the
/// old; Google omits it, so the existing one is kept.
fn apply_refresh(old: &TokenEntry, tokens: &TokenResponse, now: i64) -> TokenEntry {
    TokenEntry {
        refresh_token: tokens
            .refresh_token
            .clone()
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| old.refresh_token.clone()),
        access_token: Some(tokens.access_token.clone()),
        access_expires_at: now + tokens.expires_in.max(0),
    }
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

/// Extract the signed-in address from an ID token: the `email` claim,
/// else Microsoft's `preferred_username` (the UPN — work accounts often
/// omit `email`) when it looks like an address. The token arrives
/// directly from the provider's TLS token endpoint during code exchange,
/// so the signature does not need re-verification for account setup;
/// the bearer token itself is what authenticates mail access.
fn email_from_id_token(id_token: &str) -> Option<String> {
    let payload = id_token.split('.').nth(1)?;
    let bytes = b64url_decode(payload)?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    ["email", "preferred_username"]
        .iter()
        .filter_map(|k| v.get(*k).and_then(|e| e.as_str()))
        .map(str::trim)
        .find(|s| s.contains('@'))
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

/// POST a form to the provider's token endpoint over native-tls.
/// (Unit-tested at the parse layer; live transport needs network+certs.)
fn post_token(provider: OAuthProvider, params: &[(String, String)]) -> ProtoResult<TokenResponse> {
    let ep = endpoints(provider);
    let body = form_encode(params);
    let connector = native_tls::TlsConnector::new().map_err(|e| ProtoError::Auth(e.to_string()))?;
    let tcp = crate::connect_tcp(ep.token_host, 443)?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(30)));
    let mut tls = connector
        .connect(ep.token_host, tcp)
        .map_err(|e| ProtoError::Auth(e.to_string()))?;
    let req = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        ep.token_path,
        ep.token_host,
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
    // Windows: url.dll's handler opens the default browser without a
    // shell, so the `&`s in the authorization URL are not interpreted
    // (as they would be by `cmd /c start`).
    let mut cmd = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(windows) {
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else {
        std::process::Command::new("xdg-open")
    };
    let _ = cmd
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

/// Percent-decode a query-string value (`+` = space).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                let hex = |c: u8| (c as char).to_digit(16);
                match (hex(b[i + 1]), hex(b[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 2;
                    }
                    _ => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Value of `key` in a raw query string, percent-decoded.
fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (k == key).then(|| percent_decode(v))
    })
}

/// Bind the loopback redirect listener(s): 127.0.0.1 on an ephemeral
/// port, plus ::1 on the same port when available (browsers may resolve
/// `localhost` to either). All are non-blocking for polling.
fn bind_loopback() -> Result<(Vec<TcpListener>, u16), String> {
    let v4 = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let port = v4.local_addr().map_err(|e| e.to_string())?.port();
    let mut listeners = vec![v4];
    if let Ok(v6) = TcpListener::bind(("::1", port)) {
        listeners.push(v6);
    }
    for l in &listeners {
        l.set_nonblocking(true).map_err(|e| e.to_string())?;
    }
    Ok((listeners, port))
}

const SIGNIN_OK_PAGE: &str = "<html><body><h2>Bloodbird signed in</h2><p>You can close this tab and return to Bloodbird.</p></body></html>";
const SIGNIN_FAIL_PAGE: &str = "<html><body><h2>Bloodbird sign-in failed</h2><p>Return to Bloodbird for details.</p></body></html>";

/// Wait for the provider's redirect and return its query string.
/// Connections that carry neither `code` nor `error` (favicon fetches,
/// speculative pre-connects) get a 404 and are skipped.
fn wait_for_redirect(listeners: &[TcpListener], timeout: Duration) -> Result<String, String> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if std::time::Instant::now() >= deadline {
            return Err("timed out waiting for the browser sign-in".into());
        }
        let mut accepted = None;
        for l in listeners {
            match l.accept() {
                Ok((c, _)) => {
                    accepted = Some(c);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        let Some(mut conn) = accepted else {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        conn.set_nonblocking(false).ok();
        conn.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut buf = vec![0u8; 8192];
        let n = match conn.read(&mut buf) {
            Ok(n) => n,
            Err(_) => continue,
        };
        let req = String::from_utf8_lossy(&buf[..n]).into_owned();
        let target = req
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("");
        let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
        let is_code = query_param(query, "code").is_some();
        let is_error = query_param(query, "error").is_some();
        if !is_code && !is_error {
            conn.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .ok();
            continue;
        }
        let page = if is_code {
            SIGNIN_OK_PAGE
        } else {
            SIGNIN_FAIL_PAGE
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            page.len(),
            page
        );
        conn.write_all(resp.as_bytes()).ok();
        let _ = conn.flush();
        return Ok(query.to_string());
    }
}

/// Full installed-app sign-in: browser consent → code → tokens.
/// `client_secret` is `None` for public clients (Microsoft).
/// `login_hint` pre-fills the account picker when it is an address.
/// `announce_url` is called with the auth URL so callers (CLI/GUI) can
/// show it in case the browser did not open.
pub fn run_loopback_oauth<F: FnOnce(&str)>(
    provider: OAuthProvider,
    client_id: &str,
    client_secret: Option<&str>,
    login_hint: Option<&str>,
    announce_url: F,
) -> Result<LoopbackOutcome, String> {
    let name = provider.label();
    let (listeners, port) = bind_loopback()?;
    let redirect_uri = format!("http://{}:{}/", endpoints(provider).redirect_host, port);
    let verifier = pkce_verifier()?;
    let url = build_auth_url(
        provider,
        client_id,
        &redirect_uri,
        &pkce_challenge(&verifier),
        login_hint,
    );
    announce_url(&url);
    open_browser(&url);
    let query = wait_for_redirect(&listeners, Duration::from_secs(600))?;
    if let Some(e) = query_param(&query, "error") {
        let desc = query_param(&query, "error_description").unwrap_or_default();
        return Err(format!(
            "{} sign-in declined or failed: {}{}{}",
            name,
            e,
            if desc.is_empty() { "" } else { ": " },
            desc
        ));
    }
    let code = query_param(&query, "code").ok_or("no authorization code in redirect")?;
    let mut params: Vec<(String, String)> = vec![
        ("client_id".into(), client_id.to_string()),
        ("grant_type".into(), "authorization_code".into()),
        ("code".into(), code),
        ("redirect_uri".into(), redirect_uri),
        ("code_verifier".into(), verifier),
    ];
    if let Some(s) = client_secret.filter(|s| !s.is_empty()) {
        params.push(("client_secret".into(), s.to_string()));
    }
    if provider == OAuthProvider::Microsoft {
        params.push(("scope".into(), endpoints(provider).scope.into()));
    }
    let tokens = post_token(provider, &params).map_err(|e| e.to_string())?;
    let refresh = tokens.refresh_token.clone().ok_or_else(|| match provider {
        OAuthProvider::Google => "Google did not return a refresh token (revoke prior access at myaccount.google.com/permissions and retry)".to_string(),
        OAuthProvider::Microsoft => "Microsoft did not return a refresh token (the offline_access permission was not granted)".to_string(),
    })?;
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
        let url = build_auth_url(
            OAuthProvider::Google,
            "my-client",
            "http://127.0.0.1:53123/",
            "test-challenge_123",
            None,
        );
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
        assert!(!url.contains("login_hint"));
    }

    #[test]
    fn microsoft_auth_url_shape() {
        let url = build_auth_url(
            OAuthProvider::Microsoft,
            "ms-client",
            "http://localhost:53123/",
            "chal",
            Some("me@contoso.com"),
        );
        assert!(
            url.starts_with("https://login.microsoftonline.com/common/oauth2/v2.0/authorize?"),
            "{}",
            url
        );
        assert!(
            url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A53123%2F"),
            "{}",
            url
        );
        assert!(url.contains("IMAP.AccessAsUser.All"), "{}", url);
        assert!(url.contains("SMTP.Send"), "{}", url);
        assert!(url.contains("offline_access"), "{}", url);
        assert!(url.contains("prompt=select_account"), "{}", url);
        assert!(url.contains("login_hint=me%40contoso.com"), "{}", url);
        // Google-only parameters must not leak into the Microsoft request.
        assert!(!url.contains("access_type"), "{}", url);
        assert!(!url.contains("mail.google.com"), "{}", url);
    }

    #[test]
    fn query_param_decoding() {
        let q = "code=M.C5_BAY.2.U%2Babc&state=x&error_description=AADSTS65004%3A+User+declined";
        assert_eq!(query_param(q, "code").as_deref(), Some("M.C5_BAY.2.U+abc"));
        assert_eq!(
            query_param(q, "error_description").as_deref(),
            Some("AADSTS65004: User declined")
        );
        assert_eq!(query_param(q, "error"), None);
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%41"), "%zzA");
    }

    #[test]
    fn loopback_skips_stray_requests() {
        let (listeners, port) = bind_loopback().unwrap();
        let client = std::thread::spawn(move || {
            let send = |req: &str| {
                let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                c.write_all(req.as_bytes()).unwrap();
                let mut resp = String::new();
                c.read_to_string(&mut resp).unwrap();
                resp
            };
            let stray = send("GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n");
            let real = send("GET /?code=abc%2Fdef&state=s HTTP/1.1\r\nHost: localhost\r\n\r\n");
            (stray, real)
        });
        let query = wait_for_redirect(&listeners, Duration::from_secs(10)).unwrap();
        let (stray, real) = client.join().unwrap();
        assert!(stray.starts_with("HTTP/1.1 404"), "{}", stray);
        assert!(real.contains("Bloodbird signed in"), "{}", real);
        assert_eq!(query_param(&query, "code").as_deref(), Some("abc/def"));
    }

    #[test]
    fn oauth_config_serde_compat() {
        // Pre-Microsoft configs have no `provider`: they are Google.
        let old: rustbird_core::OAuthConfig =
            serde_json::from_str(r#"{"client_id":"c","client_secret_env":"S"}"#).unwrap();
        assert_eq!(old.provider, OAuthProvider::Google);
        // Google configs serialize exactly as before (no new key).
        let json = serde_json::to_string(&old).unwrap();
        assert!(!json.contains("provider"), "{}", json);
        // Microsoft round-trips, and may omit the secret env entirely.
        let ms: rustbird_core::OAuthConfig =
            serde_json::from_str(r#"{"provider":"microsoft","client_id":"m"}"#).unwrap();
        assert_eq!(ms.provider, OAuthProvider::Microsoft);
        assert!(ms.client_secret_env.is_empty());
        let back: rustbird_core::OAuthConfig =
            serde_json::from_str(&serde_json::to_string(&ms).unwrap()).unwrap();
        assert_eq!(back, ms);
    }

    #[test]
    fn refresh_rotation() {
        let old = TokenEntry {
            refresh_token: "r-old".into(),
            access_token: Some("a-old".into()),
            access_expires_at: 0,
        };
        // Microsoft: rotated refresh token replaces the stored one.
        let ms = parse_token_response(
            r#"{"access_token":"a2","refresh_token":"r-new","expires_in":3600}"#,
        )
        .unwrap();
        let e = apply_refresh(&old, &ms, 1000);
        assert_eq!(e.refresh_token, "r-new");
        assert_eq!(e.access_token.as_deref(), Some("a2"));
        assert_eq!(e.access_expires_at, 4600);
        // Google: no refresh token in the response → keep the old one.
        let g = parse_token_response(r#"{"access_token":"a3","expires_in":3599}"#).unwrap();
        assert_eq!(apply_refresh(&old, &g, 0).refresh_token, "r-old");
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
        // Microsoft work account: no `email`, UPN in `preferred_username`.
        let ms = format!(
            "x.{}.y",
            b64url_nopad(br#"{"preferred_username":"me@contoso.onmicrosoft.com","name":"Me"}"#)
        );
        assert_eq!(
            email_from_id_token(&ms).as_deref(),
            Some("me@contoso.onmicrosoft.com")
        );
        // A non-address preferred_username (e.g. a phone number) is ignored.
        let phone = format!(
            "x.{}.y",
            b64url_nopad(br#"{"preferred_username":"+15550100"}"#)
        );
        assert_eq!(email_from_id_token(&phone), None);
    }

    #[test]
    fn pkce_rfc7636_vector() {
        // RFC 7636 Appendix B test vector.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let v = pkce_verifier().unwrap();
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
                provider: OAuthProvider::Google,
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
            resolve_secret_with(&mk_cfg("own-client"), env)
                .unwrap()
                .as_deref(),
            Some("my-secret")
        );
        // No env value: hard error, never a built-in fallback secret.
        let none = |_: &str| None;
        let err = resolve_secret_with(&mk_cfg("own-client"), none).unwrap_err();
        assert!(err.to_string().contains("GOOGLE_OAUTH_SECRET"), "{}", err);
        // Google with no secret env configured: error, not a public client.
        let mut g = mk_cfg("own-client");
        g.oauth.as_mut().unwrap().client_secret_env = String::new();
        assert!(resolve_secret_with(&g, none).is_err());
        // Microsoft public client: no secret env → no secret sent.
        let mut ms = mk_cfg("ms-client");
        ms.host = "outlook.office365.com".into();
        let o = ms.oauth.as_mut().unwrap();
        o.provider = OAuthProvider::Microsoft;
        o.client_secret_env = String::new();
        assert_eq!(resolve_secret_with(&ms, none).unwrap(), None);
        // ...but a named, unset secret env var is still an error.
        ms.oauth.as_mut().unwrap().client_secret_env = "MS_SECRET".into();
        assert!(resolve_secret_with(&ms, none).is_err());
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
    fn forced_refresh_ignores_cached_access_token() {
        let dir = std::env::temp_dir().join(format!(
            "rustbird-oauth-force-refresh-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = ServerConfig {
            host: "imap.gmail.com".into(),
            port: 993,
            security: rustbird_core::Security::Tls,
            username: "me@gmail.com".into(),
            password_env: None,
            password_keychain: None,
            oauth: Some(rustbird_core::OAuthConfig {
                provider: OAuthProvider::Google,
                client_id: "cid".into(),
                client_secret_env: "S".into(),
            }),
        };
        let path = store_path(&dir);
        let mut store = TokenStore::default();
        store.put(
            &cfg,
            TokenEntry {
                refresh_token: String::new(),
                access_token: Some("cached-token".into()),
                access_expires_at: now_unix() + 3600,
            },
        );
        store.save(&path).unwrap();
        // Normal lookup accepts the still-valid cached access token.
        assert_eq!(bearer_token(&cfg, &dir).unwrap(), "cached-token");
        // A rejected token must bypass the cache and require a refresh token.
        let err = refresh_bearer_token(&cfg, &dir).unwrap_err();
        assert!(err.to_string().contains("no OAuth refresh token"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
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
                provider: OAuthProvider::Google,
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
