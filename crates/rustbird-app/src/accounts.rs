// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's account wizard
// (ISPDB + OAuth2Module path) (MPL-2.0); see NOTICE.

//! Account provisioning: one-click OAuth accounts (Gmail, Microsoft 365
//! / Outlook.com: browser sign-in → account created from the ID-token
//! email) and storing OAuth tokens for an existing account's servers.
//! Thunderbird equivalent: the account wizard's ISPDB + OAuth2Module path.

use crate::{AppError, AppResult};
use rustbird_core::*;
use rustbird_proto::oauth::{self, LoopbackOutcome};
use std::path::{Path, PathBuf};

/// Folders excluded from sync on new Gmail accounts: All Mail holds a
/// second copy of every message already synced via its labels.
const GMAIL_DEFAULT_EXCLUDE: &str = "[Gmail]/All Mail";

/// Inputs for a one-click OAuth account (Gmail or Microsoft).
#[derive(Clone, Debug, Default)]
pub struct OAuthSetup {
    /// Which provider to sign in with.
    pub provider: OAuthProvider,
    /// OAuth client ID; `None`/blank → the provider default
    /// ([`oauth::default_client_id`]: env / `<profile>/.env`, or for
    /// Microsoft a build-time ID).
    pub client_id: Option<String>,
    /// Env var holding the client secret; `None`/blank → the provider
    /// default (Google: GOOGLE_OAUTH_SECRET; Microsoft: none, public client).
    pub client_secret_env: Option<String>,
    /// Used only when the provider does not return an ID-token email;
    /// also sent as the sign-in `login_hint`.
    pub email_fallback: Option<String>,
    /// Display name; defaults to the email.
    pub name: Option<String>,
    /// Gmail only: sync `[Gmail]/All Mail` too (off by default: it
    /// duplicates labels).
    pub include_all_mail: bool,
}

/// Former name of [`OAuthSetup`] (Gmail-only era).
pub type GmailSetup = OAuthSetup;

/// An OAuth sign-in whose client ID/secret are resolved, ready to open
/// the browser. Split from [`OAuthSignIn::run`] so a GUI can report
/// configuration errors inline before spawning the blocking part.
#[derive(Clone, Debug)]
pub struct OAuthSignIn {
    profile_dir: PathBuf,
    setup: OAuthSetup,
    oauth: OAuthConfig,
    secret: Option<String>,
}

/// Former name of [`OAuthSignIn`].
pub type GmailSignIn = OAuthSignIn;

fn non_empty(s: &Option<String>) -> Option<String> {
    s.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Resolve the OAuth client config for `provider` from optional explicit
/// values, falling back to the provider defaults. Fails when no client ID
/// is available.
pub fn resolve_oauth_config(
    profile_dir: &Path,
    provider: OAuthProvider,
    client_id: Option<String>,
    client_secret_env: Option<String>,
) -> AppResult<OAuthConfig> {
    let client_id = non_empty(&client_id)
        .or_else(|| oauth::default_client_id(provider, profile_dir))
        .ok_or_else(|| AppError::Msg(oauth::missing_client_id_hint(provider).into()))?;
    let client_secret_env = non_empty(&client_secret_env)
        .unwrap_or_else(|| oauth::default_secret_env(provider).to_string());
    Ok(OAuthConfig {
        provider,
        client_id,
        client_secret_env,
    })
}

/// Resolve the OAuth client for a one-click account; fails fast (no
/// browser) when the client ID or a required secret is missing.
pub fn prepare_oauth_account(profile_dir: &Path, setup: OAuthSetup) -> AppResult<OAuthSignIn> {
    let oauth_cfg = resolve_oauth_config(
        profile_dir,
        setup.provider,
        setup.client_id.clone(),
        setup.client_secret_env.clone(),
    )?;
    let probe = preset_servers(setup.provider, "", &oauth_cfg).0;
    let secret = oauth::resolve_client_secret(&probe, profile_dir)?;
    Ok(OAuthSignIn {
        profile_dir: profile_dir.to_path_buf(),
        setup,
        oauth: oauth_cfg,
        secret,
    })
}

/// One-click Gmail (kept for existing callers): [`prepare_oauth_account`]
/// with the Google provider.
pub fn prepare_gmail(profile_dir: &Path, mut setup: OAuthSetup) -> AppResult<OAuthSignIn> {
    setup.provider = OAuthProvider::Google;
    prepare_oauth_account(profile_dir, setup)
}

impl OAuthSignIn {
    /// Provider this sign-in is for.
    pub fn provider(&self) -> OAuthProvider {
        self.oauth.provider
    }

    /// Blocking: open the browser, wait for consent, then create or
    /// update the account in the profile and store its tokens.
    /// `announce_url` receives the consent URL (for when no browser opens).
    pub fn run<F: FnOnce(&str)>(self, announce_url: F) -> AppResult<Account> {
        let hint = non_empty(&self.setup.email_fallback);
        let outcome = oauth::run_loopback_oauth(
            self.oauth.provider,
            &self.oauth.client_id,
            self.secret.as_deref(),
            hint.as_deref(),
            announce_url,
        )
        .map_err(AppError::Msg)?;
        provision_oauth_account(&self.profile_dir, &self.setup, &self.oauth, &outcome)
    }
}

fn oauth_server(
    host: &str,
    port: u16,
    security: Security,
    email: &str,
    oauth_cfg: &OAuthConfig,
) -> ServerConfig {
    ServerConfig {
        host: host.to_string(),
        port,
        security,
        username: email.to_string(),
        password_env: None,
        password_keychain: None,
        oauth: Some(oauth_cfg.clone()),
    }
}

/// IMAP, POP3 and SMTP servers for a provider's hosted mail.
/// Microsoft: the same hosts serve Microsoft 365 work/school accounts
/// and Outlook.com / Hotmail / Live personal accounts.
pub fn preset_servers(
    provider: OAuthProvider,
    email: &str,
    oauth_cfg: &OAuthConfig,
) -> (ServerConfig, ServerConfig, ServerConfig) {
    let s = |host: &str, port: u16, sec: Security| oauth_server(host, port, sec, email, oauth_cfg);
    match provider {
        OAuthProvider::Google => (
            s("imap.gmail.com", 993, Security::Tls),
            s("pop.gmail.com", 995, Security::Tls),
            s("smtp.gmail.com", 465, Security::Tls),
        ),
        OAuthProvider::Microsoft => (
            s("outlook.office365.com", 993, Security::Tls),
            s("outlook.office365.com", 995, Security::Tls),
            s("smtp.office365.com", 587, Security::StartTls),
        ),
    }
}

/// Build the account from a completed sign-in, store tokens for each
/// server, and upsert it into the profile (an existing account with the
/// same email keeps its id, so its sync maps stay valid).
fn provision_oauth_account(
    profile_dir: &Path,
    setup: &OAuthSetup,
    oauth_cfg: &OAuthConfig,
    outcome: &LoopbackOutcome,
) -> AppResult<Account> {
    // The ID-token email is whose tokens these are; a typed email is
    // only a fallback (a mismatch would make XOAUTH2 fail).
    let email = non_empty(&outcome.email).or_else(|| non_empty(&setup.email_fallback)).ok_or_else(|| {
        AppError::Msg("sign-in succeeded but the email could not be determined (no ID token); provide the email address".into())
    })?;
    let provider = oauth_cfg.provider;
    let (imap, pop3, smtp) = preset_servers(provider, &email, oauth_cfg);
    store_tokens(profile_dir, [&imap, &pop3, &smtp], outcome)?;
    let sync_exclude_folders = match provider {
        OAuthProvider::Google if !setup.include_all_mail => vec![GMAIL_DEFAULT_EXCLUDE.to_string()],
        _ => Vec::new(),
    };
    let default_id = match provider {
        OAuthProvider::Google => "gmail",
        OAuthProvider::Microsoft => "outlook",
    };
    let mut profile = Profile::load(profile_dir);
    let base_id = email
        .split('@')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(default_id);
    let mut acc = Account {
        id: unique_account_id(&profile, &email, base_id),
        name: non_empty(&setup.name).unwrap_or_else(|| email.clone()),
        email,
        imap: Some(imap),
        pop3: Some(pop3),
        smtp: Some(smtp),
        signature: None,
        sync_exclude_folders,
        folder_prefix: None,
    };
    acc.id = profile.upsert_account(acc.clone());
    profile.save(profile_dir)?;
    Ok(acc)
}

/// Id for a one-click account: an existing account with the same email
/// keeps its id; otherwise `base` (the email's local part), made unique
/// so `upsert_account` (which matches by id *or* email) never replaces a
/// different account — e.g. `me@outlook.com` next to `me@gmail.com`.
fn unique_account_id(profile: &Profile, email: &str, base: &str) -> String {
    if let Some(a) = profile
        .accounts
        .iter()
        .find(|a| a.email.eq_ignore_ascii_case(email))
    {
        return a.id.clone();
    }
    let taken = |id: &str| profile.accounts.iter().any(|a| a.id == id);
    if !taken(base) {
        return base.to_string();
    }
    let domain = email
        .split('@')
        .nth(1)
        .and_then(|d| d.split('.').next())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !domain.is_empty() {
        let cand = format!("{}-{}", base, domain);
        if !taken(&cand) {
            return cand;
        }
    }
    (2..)
        .map(|n| format!("{}-{}", base, n))
        .find(|c| !taken(c))
        .expect("unbounded id search")
}

/// Store one sign-in's tokens for each server config; returns the
/// `host:port` list written. Fails on the first save error.
pub fn store_tokens<'a>(
    profile_dir: &Path,
    cfgs: impl IntoIterator<Item = &'a ServerConfig>,
    outcome: &LoopbackOutcome,
) -> AppResult<Vec<String>> {
    let mut saved = Vec::new();
    for cfg in cfgs {
        oauth::save_tokens(
            profile_dir,
            cfg,
            outcome.refresh_token.clone(),
            outcome.access_token.clone(),
            outcome.expires_at,
        )?;
        saved.push(format!("{}:{}", cfg.host, cfg.port));
    }
    Ok(saved)
}

/// Authentication status shown beside each account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthState {
    Ok,
    PasswordMissing,
    AppPasswordRequired,
    OAuthRequired,
}

impl AuthState {
    pub fn label(self) -> &'static str {
        match self {
            AuthState::Ok => "OK",
            AuthState::PasswordMissing => "Password missing",
            AuthState::AppPasswordRequired => "App password required",
            AuthState::OAuthRequired => "OAuth sign-in required",
        }
    }
    pub fn detail(self) -> &'static str {
        match self {
            AuthState::Ok => "Credentials are configured",
            AuthState::PasswordMissing => {
                "Set an app password or configure the named env var in <profile>/.env"
            }
            AuthState::AppPasswordRequired => {
                "Gmail/Outlook password auth needs an app password (or use OAuth sign-in)"
            }
            AuthState::OAuthRequired => "Finish OAuth sign-in to store a refresh token",
        }
    }
    pub fn usable(self) -> bool {
        matches!(self, AuthState::Ok | AuthState::AppPasswordRequired)
    }
}

/// Incoming server used to judge an account's authentication state.
fn primary_server(acc: &Account) -> Option<&ServerConfig> {
    acc.imap
        .as_ref()
        .or(acc.pop3.as_ref())
        .or(acc.smtp.as_ref())
}

fn is_app_password_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h.contains("gmail.com")
        || h.contains("googlemail.com")
        || h.contains("outlook.")
        || h.contains("office365.")
        || h.contains("hotmail.")
        || h.contains("live.com")
}

pub fn account_auth_state(profile_dir: &Path, acc: &Account) -> AuthState {
    let Some(cfg) = primary_server(acc) else {
        return AuthState::Ok;
    };
    if cfg.oauth.is_some() {
        return if rustbird_proto::oauth::has_stored_token(profile_dir, cfg) {
            AuthState::Ok
        } else {
            AuthState::OAuthRequired
        };
    }
    if cfg.password().is_none() {
        return AuthState::PasswordMissing;
    }
    if is_app_password_host(&cfg.host) {
        AuthState::AppPasswordRequired
    } else {
        AuthState::Ok
    }
}

/// Whether credentials exist that can actually be used for IDLE/sync.
pub fn has_usable_credentials(profile_dir: &Path, acc: &Account) -> bool {
    account_auth_state(profile_dir, acc).usable()
}

/// Env var name to save an app password under when the form left it blank.
pub fn derived_password_env(acc: &Account) -> String {
    let cfg = primary_server(acc).and_then(|c| c.password_env.as_deref());
    if let Some(v) = cfg.map(str::trim).filter(|v| !v.is_empty()) {
        return v.to_string();
    }
    let clean: String = acc
        .id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("PW_{}_MAIL", clean.trim_matches('_'))
}

/// Connect to the account's incoming server and authenticate, returning a
/// short success line with the server's response or the exact error text.
pub fn test_login(profile_dir: &Path, acc: &Account) -> Result<String, String> {
    if let Some(cfg) = &acc.imap {
        let mut client = rustbird_proto::connect_imap(cfg)
            .map_err(|e| format!("IMAP connect {} failed: {}", cfg.endpoint(), e))?;
        rustbird_proto::authenticate_imap(&mut client, cfg, profile_dir)
            .map_err(|e| format!("IMAP login {} failed: {}", cfg.endpoint(), e))?;
        let _ = client.logout();
        return Ok(format!("IMAP login succeeded ({})", cfg.endpoint()));
    }
    if let Some(cfg) = &acc.pop3 {
        let mut client = rustbird_proto::connect_pop3(cfg)
            .map_err(|e| format!("POP3 connect {} failed: {}", cfg.endpoint(), e))?;
        rustbird_proto::authenticate_pop3(&mut client, cfg, profile_dir)
            .map_err(|e| format!("POP3 login {} failed: {}", cfg.endpoint(), e))?;
        let _ = client.quit();
        return Ok(format!("POP3 login succeeded ({})", cfg.endpoint()));
    }
    Err("No incoming (IMAP/POP3) server configured for this account".into())
}

/// OAuth onboarding readiness and step-by-step instructions for a provider.
pub fn oauth_guide(profile_dir: &Path, provider: OAuthProvider) -> (bool, Vec<String>) {
    let ready = resolve_oauth_config(profile_dir, provider, None, None).is_ok();
    let steps = match provider {
        OAuthProvider::Google => vec![
            "1. Create a Google Cloud OAuth client (Desktop app) and enable Gmail API.".into(),
            "2. Put GOOGLE_OAUTH_CLIENT_ID and GOOGLE_OAUTH_SECRET in <profile>/.env or the env.".into(),
            "3. Click Sign in with Google (or Add Gmail) and approve access in the browser.".into(),
            "4. Rustbird stores the refresh token in the encrypted profile and syncs immediately.".into(),
        ],
        OAuthProvider::Microsoft => vec![
            "1. Register an Entra ID app with public client / loopback redirect and Mail IMAP/POP/SMTP scopes.".into(),
            "2. Set MICROSOFT_OAUTH_CLIENT_ID in <profile>/.env or use a build with RUSTBIRD_MICROSOFT_CLIENT_ID.".into(),
            "3. Click Sign in with Microsoft (or Add Outlook); no client secret is needed.".into(),
            "4. Rustbird stores the rotated refresh token and syncs immediately.".into(),
        ],
    };
    (ready, steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acc(id: &str, email: &str) -> Account {
        Account {
            id: id.into(),
            name: String::new(),
            email: email.into(),
            imap: None,
            pop3: None,
            smtp: None,
            signature: None,
            sync_exclude_folders: Vec::new(),
            folder_prefix: None,
        }
    }

    #[test]
    fn unique_ids_never_clobber_other_accounts() {
        let mut p = Profile::default();
        p.accounts.push(acc("me", "me@gmail.com"));
        // Same email: keeps its id (re-sign-in updates in place).
        assert_eq!(unique_account_id(&p, "ME@gmail.com", "me"), "me");
        // Same local part, different email: disambiguated by domain.
        assert_eq!(unique_account_id(&p, "me@outlook.com", "me"), "me-outlook");
        p.accounts.push(acc("me-outlook", "me@outlook.com"));
        assert_eq!(unique_account_id(&p, "me@outlook.de", "me"), "me-2");
        // Free id: used as is.
        assert_eq!(unique_account_id(&p, "you@outlook.com", "you"), "you");
    }

    #[test]
    fn microsoft_preset_hosts() {
        let cfg = OAuthConfig {
            provider: OAuthProvider::Microsoft,
            client_id: "cid".into(),
            client_secret_env: String::new(),
        };
        let (imap, pop3, smtp) = preset_servers(OAuthProvider::Microsoft, "me@contoso.com", &cfg);
        assert_eq!(
            (imap.host.as_str(), imap.port, imap.security),
            ("outlook.office365.com", 993, Security::Tls)
        );
        assert_eq!(
            (pop3.host.as_str(), pop3.port),
            ("outlook.office365.com", 995)
        );
        assert_eq!(
            (smtp.host.as_str(), smtp.port, smtp.security),
            ("smtp.office365.com", 587, Security::StartTls)
        );
        for c in [&imap, &pop3, &smtp] {
            assert_eq!(c.username, "me@contoso.com");
            assert_eq!(c.oauth.as_ref().unwrap().provider, OAuthProvider::Microsoft);
        }
    }

    #[test]
    fn microsoft_public_client_needs_no_secret() {
        let dir = std::env::temp_dir().join(format!("rustbird-ms-prep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let setup = OAuthSetup {
            provider: OAuthProvider::Microsoft,
            client_id: Some("ms-client-id".into()),
            ..Default::default()
        };
        let signin = prepare_oauth_account(&dir, setup).unwrap();
        assert_eq!(signin.provider(), OAuthProvider::Microsoft);
        assert!(signin.secret.is_none());
        assert!(signin.oauth.client_secret_env.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
