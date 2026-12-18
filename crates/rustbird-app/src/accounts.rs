// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's account wizard
// (ISPDB + OAuth2Module path) (MPL-2.0); see NOTICE.

//! Account provisioning: one-click Gmail (browser OAuth sign-in →
//! account created from the ID-token email) and storing OAuth tokens
//! for an existing account's servers. Thunderbird equivalent: the
//! account wizard's ISPDB + OAuth2Module path.

use crate::{AppError, AppResult};
use rustbird_core::*;
use rustbird_proto::oauth::{self, LoopbackOutcome};
use std::path::{Path, PathBuf};

/// Folders excluded from sync on new Gmail accounts: All Mail holds a
/// second copy of every message already synced via its labels.
const GMAIL_DEFAULT_EXCLUDE: &str = "[Gmail]/All Mail";

/// Inputs for one-click Gmail.
#[derive(Clone, Debug, Default)]
pub struct GmailSetup {
    /// OAuth client ID; `None` → GOOGLE_OAUTH_CLIENT_ID from env / `<profile>/.env`.
    pub client_id: Option<String>,
    /// Env var holding the client secret; `None` → the default name.
    pub client_secret_env: Option<String>,
    /// Used only when Google does not return an ID-token email.
    pub email_fallback: Option<String>,
    /// Display name; defaults to the email.
    pub name: Option<String>,
    /// Sync `[Gmail]/All Mail` too (off by default: it duplicates labels).
    pub include_all_mail: bool,
}

/// A Gmail sign-in whose client ID/secret are resolved, ready to open
/// the browser. Split from [`GmailSignIn::run`] so a GUI can report
/// configuration errors inline before spawning the blocking part.
#[derive(Clone, Debug)]
pub struct GmailSignIn {
    profile_dir: PathBuf,
    setup: GmailSetup,
    oauth: OAuthConfig,
    secret: String,
}

fn non_empty(s: &Option<String>) -> Option<String> {
    s.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Resolve the OAuth client for Gmail; fails fast (no browser) when the
/// client ID or secret is missing.
pub fn prepare_gmail(profile_dir: &Path, setup: GmailSetup) -> AppResult<GmailSignIn> {
    let client_id = non_empty(&setup.client_id).or_else(|| oauth::env_client_id(profile_dir)).ok_or_else(|| {
        AppError::Msg(
            "no OAuth client ID: pass one or set GOOGLE_OAUTH_CLIENT_ID in the env / <profile>/.env \
             (your own Google Desktop OAuth client; see .env.example)"
                .into(),
        )
    })?;
    let client_secret_env = non_empty(&setup.client_secret_env)
        .unwrap_or_else(|| oauth::GOOGLE_OAUTH_SECRET_ENV.to_string());
    let oauth_cfg = OAuthConfig {
        client_id,
        client_secret_env,
    };
    let probe = gmail_server("imap.gmail.com", 993, "", &oauth_cfg);
    let secret = oauth::resolve_client_secret(&probe, profile_dir)?;
    Ok(GmailSignIn {
        profile_dir: profile_dir.to_path_buf(),
        setup,
        oauth: oauth_cfg,
        secret,
    })
}

impl GmailSignIn {
    /// Blocking: open the browser, wait for consent, then create or
    /// update the account in the profile and store its tokens.
    /// `announce_url` receives the consent URL (for when no browser opens).
    pub fn run<F: FnOnce(&str)>(self, announce_url: F) -> AppResult<Account> {
        let outcome = oauth::run_loopback_oauth(&self.oauth.client_id, &self.secret, announce_url)
            .map_err(AppError::Msg)?;
        provision_gmail(&self.profile_dir, &self.setup, &self.oauth, &outcome)
    }
}

fn gmail_server(host: &str, port: u16, email: &str, oauth_cfg: &OAuthConfig) -> ServerConfig {
    ServerConfig {
        host: host.to_string(),
        port,
        security: Security::Tls,
        username: email.to_string(),
        password_env: None,
        password_keychain: None,
        oauth: Some(oauth_cfg.clone()),
    }
}

/// Build the Gmail account from a completed sign-in, store tokens for
/// each server, and upsert it into the profile (an existing account with
/// the same email keeps its id, so its sync maps stay valid).
fn provision_gmail(
    profile_dir: &Path,
    setup: &GmailSetup,
    oauth_cfg: &OAuthConfig,
    outcome: &LoopbackOutcome,
) -> AppResult<Account> {
    // The ID-token email is whose tokens these are; a typed email is
    // only a fallback (a mismatch would make XOAUTH2 fail).
    let email = non_empty(&outcome.email).or_else(|| non_empty(&setup.email_fallback)).ok_or_else(|| {
        AppError::Msg("sign-in succeeded but the email could not be determined (no ID token); provide the email address".into())
    })?;
    let imap = gmail_server("imap.gmail.com", 993, &email, oauth_cfg);
    let pop3 = gmail_server("pop.gmail.com", 995, &email, oauth_cfg);
    let smtp = gmail_server("smtp.gmail.com", 465, &email, oauth_cfg);
    store_tokens(profile_dir, [&imap, &pop3, &smtp], outcome)?;
    let mut acc = Account {
        id: email.split('@').next().unwrap_or("gmail").to_string(),
        name: non_empty(&setup.name).unwrap_or_else(|| email.clone()),
        email,
        imap: Some(imap),
        pop3: Some(pop3),
        smtp: Some(smtp),
        signature: None,
        sync_exclude_folders: if setup.include_all_mail {
            Vec::new()
        } else {
            vec![GMAIL_DEFAULT_EXCLUDE.to_string()]
        },
        folder_prefix: None,
    };
    let mut profile = Profile::load(profile_dir);
    acc.id = profile.upsert_account(acc.clone());
    profile.save(profile_dir)?;
    Ok(acc)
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
