// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's GetNewMessages sync
// (mailnews service layer) (MPL-2.0); see NOTICE.

//! Get Messages: IMAP (UIDVALIDITY-aware UID map + CONDSTORE flag
//! sync), POP3 (UIDL-keyed map) and CalDAV, for every account.
//!
//! One implementation for `rustbird sync`, the GUI's "Get Messages"
//! button and its IDLE-triggered refresh. Each account is synced under
//! an exclusive lock on `<profile>/sync/<account>.lock`, so a cron'd CLI
//! sync and the GUI never interleave writes to the same UID map (which
//! is rewritten whole on save — concurrent writers would lose entries
//! and re-download messages).

use crate::{AppError, AppResult};
use rustbird_core::filters::FilterRule;
use rustbird_core::*;
use rustbird_proto::{authenticate_imap, authenticate_pop3, connect_imap, connect_pop3};
use rustbird_store::{Store, UidMap};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;

/// When CalDAV runs as part of a sync.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CalendarSync {
    /// Mail only.
    #[default]
    Off,
    /// Accounts whose IMAP uses OAuth (Google); failures are reported
    /// as a [`SyncEvent::Calendar`] error and do not abort the sync.
    OAuthAccounts,
    /// Every selected account; the first failure aborts the sync.
    Required,
}

#[derive(Clone, Debug)]
pub struct SyncOptions {
    /// Sync mail at all (false = calendar only).
    pub mail: bool,
    /// User explicitly asked for IMAP (suppresses the POP3 fallback).
    pub explicit_imap: bool,
    /// User explicitly asked for POP3 (skips IMAP, forces POP3).
    pub explicit_pop3: bool,
    pub calendar: CalendarSync,
    /// POP3: DELE each message after it is stored locally.
    pub delete_from_server: bool,
}

impl Default for SyncOptions {
    fn default() -> Self {
        SyncOptions {
            mail: true,
            explicit_imap: false,
            explicit_pop3: false,
            calendar: CalendarSync::Off,
            delete_from_server: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailProtocol {
    Imap,
    Pop3,
}

impl std::fmt::Display for MailProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            MailProtocol::Imap => "IMAP",
            MailProtocol::Pop3 => "POP3",
        })
    }
}

/// Progress, emitted as each account/protocol finishes. `Display`
/// renders the human status line both frontends show.
#[derive(Clone, Debug)]
pub enum SyncEvent {
    Mail {
        account: String,
        protocol: MailProtocol,
        new: usize,
        junk: usize,
        /// New messages a filter rule matched (moved, flagged, …).
        filtered: usize,
    },
    Calendar {
        account: String,
        result: Result<usize, String>,
    },
    /// Per-account failure (surfaced in the UI alongside partial success).
    Error { account: String, error: String },
}

impl std::fmt::Display for SyncEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncEvent::Mail {
                account,
                protocol,
                new,
                junk,
                filtered,
            } => {
                write!(f, "{} sync {}: {} new messages", protocol, account, new)?;
                match (*filtered, *junk) {
                    (0, 0) => {}
                    (0, j) => write!(f, " ({} to Junk)", j)?,
                    (n, 0) => write!(f, " ({} filtered)", n)?,
                    (n, j) => write!(f, " ({} filtered, {} to Junk)", n, j)?,
                }
                Ok(())
            }
            SyncEvent::Calendar {
                account,
                result: Ok(n),
            } => write!(f, "CalDAV {}: {} calendar change(s) applied", account, n),
            SyncEvent::Calendar {
                account,
                result: Err(e),
            } => write!(f, "CalDAV {}: {}", account, e),
            SyncEvent::Error { account, error } => write!(f, "ERR sync {}: {}", account, error),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SyncTotals {
    pub new: usize,
    pub junk: usize,
    pub filtered: usize,
}

/// Exclusive per-account sync lock; released on drop (or process exit).
pub(crate) struct AccountLock(#[allow(dead_code)] File);

pub(crate) fn lock_account(profile_dir: &Path, account_id: &str) -> AppResult<AccountLock> {
    let dir = profile_dir.join("sync");
    std::fs::create_dir_all(&dir)?;
    let f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(format!("{}.lock", account_id)))?;
    match f.try_lock() {
        Ok(()) => Ok(AccountLock(f)),
        Err(TryLockError::WouldBlock) => Err(AppError::Locked(format!(
            "account {} is already being synced by another Bloodbird process",
            account_id
        ))),
        Err(TryLockError::Error(e)) => Err(AppError::Io(e)),
    }
}

/// Sync `accounts` (normally `profile.accounts`, or one selected
/// account). A rejected login is retried once after re-importing newer
/// credentials from Thunderbird; per-account errors are emitted and
/// returned after the remaining accounts have been attempted.
pub fn sync_accounts(
    store: &Store,
    profile_dir: &Path,
    accounts: &[Account],
    opts: &SyncOptions,
    on_event: &mut dyn FnMut(&SyncEvent),
) -> AppResult<SyncTotals> {
    crate::backup::load_profile_env(profile_dir);
    let junk_filter = SpamFilter::load(profile_dir);
    let whitelist = AddressBook::load(profile_dir);
    let junk = junk_filter_enabled(profile_dir).then_some((&junk_filter, &whitelist));
    let rules = rustbird_core::filters::load_filters(profile_dir);
    let mut totals = SyncTotals::default();
    let mut errors: Vec<String> = Vec::new();
    for original in accounts {
        let mut acc = original.clone();
        let mut refreshed_from_thunderbird = false;
        loop {
            let run = (|| -> AppResult<()> {
                let _lock = lock_account(profile_dir, &acc.id)?;
                let mut mail = |protocol: MailProtocol, c: NewMail| {
                    totals.new += c.new;
                    totals.junk += c.junk;
                    totals.filtered += c.filtered;
                    on_event(&SyncEvent::Mail {
                        account: acc.id.clone(),
                        protocol,
                        new: c.new,
                        junk: c.junk,
                        filtered: c.filtered,
                    });
                };
                if opts.mail && !opts.explicit_pop3 {
                    if let Some(cfg) = &acc.imap {
                        let r = sync_imap(store, profile_dir, &acc, cfg, junk, &rules)
                            .map_err(|e| context("IMAP", &acc.id, e))?;
                        mail(MailProtocol::Imap, r);
                    }
                }
                // POP3 only as fallback when IMAP isn't configured (or POP3 was
                // asked for explicitly): both deliver the same mailbox, so
                // syncing both duplicates Inbox. See Account::should_sync_pop3.
                if opts.mail && acc.should_sync_pop3(opts.explicit_imap, opts.explicit_pop3) {
                    if let Some(cfg) = &acc.pop3 {
                        let r = sync_pop3(
                            store,
                            profile_dir,
                            &acc,
                            cfg,
                            junk,
                            &rules,
                            opts.delete_from_server,
                        )
                        .map_err(|e| context("POP3", &acc.id, e))?;
                        mail(MailProtocol::Pop3, r);
                    }
                }
                let calendar = match opts.calendar {
                    CalendarSync::Off => false,
                    // Google CalDAV only: Microsoft 365 has no CalDAV (Graph would be
                    // needed), so Microsoft-signed-in accounts skip calendar sync.
                    CalendarSync::OAuthAccounts => acc
                        .imap
                        .as_ref()
                        .and_then(|c| c.oauth.as_ref())
                        .is_some_and(|o| o.provider.is_google()),
                    CalendarSync::Required => true,
                };
                if calendar {
                    let result = rustbird_calendar::sync::sync_account(profile_dir, &acc);
                    if opts.calendar == CalendarSync::Required {
                        if let Err(e) = &result {
                            return Err(AppError::Msg(format!(
                                "CalDAV sync {} failed: {}",
                                acc.id, e
                            )));
                        }
                    }
                    on_event(&SyncEvent::Calendar {
                        account: acc.id.clone(),
                        result,
                    });
                }
                Ok(())
            })();
            let Err(e) = run else {
                break;
            };
            if matches!(&e, AppError::Locked(_)) {
                return Err(e);
            }
            if !refreshed_from_thunderbird && is_auth_error(&e) {
                refreshed_from_thunderbird = true;
                if let Some(updated) =
                    crate::thunderbird_creds::refresh_account_credentials_from_thunderbird(
                        profile_dir,
                        &acc.id,
                    )
                {
                    acc = updated;
                    continue;
                }
            }
            let hint = credential_hint(&acc, &format!("{}", e));
            on_event(&SyncEvent::Error {
                account: acc.id.clone(),
                error: hint.clone(),
            });
            errors.push(hint);
            break;
        }
    }
    if !errors.is_empty() {
        return Err(AppError::Msg(errors.join("; ")));
    }
    // Drop journaled message ops whose key is now known to no
    // account and no longer present locally (POP3/local-only
    // messages, ops superseded before any IMAP sync).
    if !store.journal_ops().is_empty() {
        let mut known: HashSet<String> = HashSet::new();
        if let Ok(folders) = store.list_folders() {
            for f in &folders {
                if let Ok(m) = store.flags_by_key(f) {
                    known.extend(m.into_keys());
                }
            }
        }
        for acc in accounts {
            if acc.imap.is_some() {
                let m = UidMap::load(
                    &profile_dir
                        .join("sync")
                        .join(format!("{}-imap.json", acc.id)),
                );
                known.extend(m.entries.into_values());
            }
        }
        rustbird_store::condstore::prune_journal(store, &known);
    }
    Ok(totals)
}

fn context(kind: &str, account: &str, e: AppError) -> AppError {
    match e {
        AppError::Locked(_) => e,
        e => AppError::Msg(format!("{} sync {} failed: {}", kind, account, e)),
    }
}

/// Whether a sync error means the saved credentials were rejected (or are
/// unusable), so re-importing a newer Thunderbird sign-in can help.
fn is_auth_error(e: &AppError) -> bool {
    let msg = format!("{}", e).to_ascii_lowercase();
    msg.contains("auth")
        || msg.contains("login rejected")
        || msg.contains("xoauth2")
        || msg.contains("invalid_grant")
        || msg.contains("password")
        || msg.contains("token")
}

fn require_password(cfg: &ServerConfig, kind: &str, acct: &str) -> AppResult<()> {
    if cfg.oauth.is_some() || cfg.password().is_some() {
        return Ok(());
    }
    let var = cfg
        .password_env
        .as_deref()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or("(none)");
    Err(AppError::Msg(format!(
        "{} password for account {} unavailable: set the env var named by password_env ({}) in <profile>/.env or the environment",
        kind, acct, var
    )))
}

/// Turn provider auth failures into actionable guidance while keeping the
/// original server response.
fn credential_hint(acc: &Account, msg: &str) -> String {
    let host = [&acc.imap, &acc.pop3, &acc.smtp]
        .into_iter()
        .flatten()
        .map(|c| c.host.to_ascii_lowercase())
        .next()
        .unwrap_or_default();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("basic authentication is disabled") {
        return format!(
            "{} — Microsoft accounts require sign-in: open Settings -> Accounts and use Sign in with Microsoft (OAuth)",
            msg
        );
    }
    if host.contains("gmail.com")
        && (msg.contains("AUTHENTICATIONFAILED") || lower.contains("invalid credentials"))
    {
        return format!(
            "{} - Gmail IMAP requires an App Password (Google Account -> Security -> 2-Step Verification -> App passwords) or Sign in with Google in Settings -> Accounts",
            msg
        );
    }
    if lower.contains("xoauth2") || lower.contains("user is authenticated but not connected") {
        return format!(
            "{} - the saved sign-in token was rejected; re-sign in from Settings -> Accounts (and check that IMAP is enabled for this mailbox)",
            msg
        );
    }
    if lower.contains("login rejected") || lower.contains("authentication failed") {
        if host.contains("mail.com") || host.contains("gmx.") || host.contains("web.de") {
            return format!(
                "{} - the mail provider rejected the saved password; check IMAP/POP3 access is enabled and use an app password if 2-step verification is on, then update it in Settings -> Accounts",
                msg
            );
        }
        return format!(
            "{} - the server rejected the saved password; check or update it in Settings -> Accounts",
            msg
        );
    }
    msg.to_string()
}

type Junk<'a> = Option<(&'a SpamFilter, &'a AddressBook)>;

/// Per-protocol counts of newly downloaded mail.
#[derive(Clone, Copy, Debug, Default)]
struct NewMail {
    new: usize,
    junk: usize,
    filtered: usize,
}

/// New-mail pipeline for one just-stored message (Thunderbird order:
/// message filters first, then junk classification of whatever is
/// still in the Inbox). Only Inbox mail is filtered or classified.
fn process_new_message(
    store: &Store,
    account: &str,
    junk: Junk,
    rules: &[FilterRule],
    folder: &str,
    key: &str,
    counts: &mut NewMail,
) {
    counts.new += 1;
    if special_folder(folder) != Some(SpecialFolder::Inbox) {
        return;
    }
    if let Ok((plan, dest)) = store.apply_filters(rules, Some(account), folder, key, false) {
        if !plan.is_empty() {
            counts.filtered += 1;
        }
        if !dest.eq_ignore_ascii_case(folder) {
            return;
        }
    }
    if let Some((filter, whitelist)) = junk {
        if store
            .classify_new_message(filter, whitelist, folder, key)
            .unwrap_or(false)
        {
            counts.junk += 1;
        }
    }
}

/// Drop UID-map entries under `prefix` (`<remote>#<uidvalidity>#`)
/// whose UID is not in `present`, removing the local copy unless
/// another entry still maps to it. Local only: nothing is journaled.
/// Returns the number of entries dropped.
fn remove_vanished(
    store: &Store,
    remote: &str,
    prefix: &str,
    present: &[u32],
    uidmap: &mut UidMap,
    state: &mut rustbird_store::condstore::CondstoreState,
    local_locations: &mut HashMap<String, (String, Flags)>,
) -> usize {
    let present: HashSet<u32> = present.iter().copied().collect();
    let gone: Vec<(String, u32)> = uidmap
        .entries
        .keys()
        .filter_map(|k| {
            let uid = k.strip_prefix(prefix)?.parse::<u32>().ok()?;
            (!present.contains(&uid)).then(|| (k.clone(), uid))
        })
        .collect();
    for (entry, uid) in &gone {
        state.forget(remote, *uid);
        let Some(key) = uidmap.entries.remove(entry) else {
            continue;
        };
        if uidmap.entries.values().any(|v| *v == key) {
            continue;
        }
        if let Some((folder, _)) = local_locations.remove(&key) {
            let _ = store.expunge_message_local(&folder, &key);
        }
    }
    gone.len()
}

fn normalize_message_id(mid: &str) -> String {
    mid.trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_ascii_lowercase()
}

fn sync_imap(
    store: &Store,
    profile_dir: &Path,
    acc: &Account,
    cfg: &ServerConfig,
    junk: Junk,
    rules: &[FilterRule],
) -> AppResult<NewMail> {
    require_password(cfg, "IMAP", &acc.id)?;
    let mut client = connect_imap(cfg)?;
    authenticate_imap(&mut client, cfg, profile_dir)?;
    let caps = client.capabilities().unwrap_or_default();
    let mut remote = client.list_folders_detailed()?;
    let map_path = profile_dir
        .join("sync")
        .join(format!("{}-imap.json", acc.id));
    let mut uidmap = UidMap::load(&map_path);
    let cond_path = profile_dir
        .join("sync")
        .join(format!("{}-condstore.json", acc.id));
    let mut cond_state = rustbird_store::condstore::CondstoreState::load(&cond_path);
    let acct_prefix = acc.folder_prefix();
    // Replay journaled folder CREATE/DELETE ops first, then refresh
    // the folder list so this same sync sees the results.
    {
        let names: Vec<String> = remote.iter().map(|(n, _)| n.clone()).collect();
        if rustbird_store::condstore::execute_folder_ops_in(
            store,
            &mut client,
            &names,
            &mut uidmap,
            &mut cond_state,
            &acct_prefix,
        ) > 0
        {
            remote = client.list_folders_detailed()?;
        }
    }
    let remote_names: Vec<String> = remote.iter().map(|(n, _)| n.clone()).collect();
    // Current local folder of every message (filename scan), for
    // resolving journaled moves to their present location.
    let mut local_locations: HashMap<String, (String, Flags)> = HashMap::new();
    for f in store.list_folders().unwrap_or_default() {
        if let Ok(m) = store.flags_by_key(&f) {
            for (k, fl) in m {
                local_locations.insert(k, (f.clone(), fl));
            }
        }
    }
    let mut counts = NewMail::default();
    // Remote → local folder names (special-use folders become the
    // local Sent/Drafts/Trash/Junk/Archive; see map_remote_folders).
    let local_names: HashMap<String, String> = map_remote_folders(&remote).into_iter().collect();
    for (rf, flags) in &remote {
        if folder_excluded(rf, &acc.sync_exclude_folders) {
            continue;
        }
        if flags.to_ascii_lowercase().contains("\\noselect") {
            continue;
        }
        let relative = local_names
            .get(rf)
            .cloned()
            .unwrap_or_else(|| local_folder_for_remote(rf));
        let local = format!("{}/{}", acct_prefix, relative);
        if !store.folder_exists(&local) {
            store.create_folder(&local)?;
        }
        let has_condstore = caps.iter().any(|c| c.eq_ignore_ascii_case("CONDSTORE"));
        let info = match if has_condstore {
            client.select_condstore(rf).or_else(|_| client.select(rf))
        } else {
            client.select(rf)
        } {
            Ok(info) => info,
            Err(e) => {
                // Some servers list folders they cannot open (for example
                // mail.com answers "NO unknown folder"). Skip those folders
                // instead of failing the whole account; only INBOX is vital.
                if rf.eq_ignore_ascii_case("INBOX") {
                    return Err(e.into());
                }
                continue;
            }
        };
        let prefix = format!("{}#{}#", rf, info.uidvalidity.unwrap_or(0));
        // Invalidate stale-UIDVALIDITY entries for this folder.
        let folder_prefix = format!("{}#", rf);
        uidmap
            .entries
            .retain(|k, _| !k.starts_with(&folder_prefix) || k.starts_with(&prefix));
        let mut uids = client.search_uids("ALL")?;
        // Profiles migrated from Thunderbird can already hold a folder's
        // messages locally without a Rustbird UID map. Backfill the map
        // from Message-ID headers before body fetches so the whole mailbox
        // is not downloaded again into the existing folder.
        let mapped_here = uidmap
            .entries
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .count();
        if mapped_here == 0 && !uids.is_empty() {
            if let Ok(local_ids) = store.message_ids(&local) {
                let mut by_mid: HashMap<String, VecDeque<String>> = HashMap::new();
                for (key, mid) in local_ids {
                    let norm = normalize_message_id(&mid);
                    if !norm.is_empty() {
                        by_mid.entry(norm).or_default().push_back(key);
                    }
                }
                if !by_mid.is_empty() {
                    let mut matched = 0usize;
                    let mut max_matched = 0u32;
                    for chunk in uids.chunks(200) {
                        let mut remote: Vec<(u32, Vec<u8>)> = Vec::new();
                        client.fetch_uids_each(
                            chunk,
                            "(UID BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)])",
                            |meta, reader| {
                                let Some(uid) = meta.uid else { return Ok(()) };
                                let mut raw = Vec::new();
                                std::io::Read::read_to_end(reader, &mut raw)
                                    .map_err(rustbird_proto::ProtoError::Io)?;
                                remote.push((uid, raw));
                                Ok(())
                            },
                        )?;
                        for (uid, raw) in remote {
                            let head_end = rustbird_mime::header_block_end(&raw).min(raw.len());
                            let parsed = rustbird_mime::parse_message_meta(&raw[..head_end]);
                            if let Some(mid) = parsed.message_id.as_deref() {
                                if let Some(key) = by_mid
                                    .get_mut(&normalize_message_id(mid))
                                    .and_then(VecDeque::pop_front)
                                {
                                    uidmap.entries.insert(format!("{}{}", prefix, uid), key);
                                    matched += 1;
                                    max_matched = max_matched.max(uid);
                                }
                            }
                        }
                    }
                    if matched > 0 {
                        // Existing local mail is already present; do not
                        // re-download old server messages that local lacks
                        // (often a failed pre-batching sync). Reserve only
                        // unmatched UIDs at or below the newest matched UID;
                        // higher UIDs are new mail and must be downloaded.
                        for &uid in &uids {
                            if uid > max_matched {
                                continue;
                            }
                            let k = format!("{}{}", prefix, uid);
                            uidmap
                                .entries
                                .entry(k)
                                .or_insert_with(|| "__rustbird_missing_local__".to_string());
                        }
                    }
                    uidmap.save(&map_path)?;
                }
            }
        }
        // Replay journaled move/delete ops sourced from this folder
        // before anything reads the folder's UIDs again (a moved-out
        // UID would otherwise look "missing" and be re-downloaded).
        if info.read_write {
            let executed = rustbird_store::condstore::execute_message_ops_in(
                store,
                &mut client,
                &caps,
                &remote_names,
                rf,
                &mut uidmap,
                &mut cond_state,
                &mut local_locations,
                &acct_prefix,
            );
            if executed > 0 {
                uids = client.search_uids("ALL")?;
            }
        }
        // Push local flag changes (e.g. read/star in the GUI) before
        // pulling server changes, so the pull cannot clobber a
        // not-yet-uploaded local toggle. Best-effort, like the pull.
        let mut pushed_local = false;
        if info.read_write {
            let pushed = rustbird_store::condstore::push_folder_flags(
                store,
                &mut client,
                rf,
                &local,
                &uidmap,
                &mut cond_state,
                info.uidvalidity.unwrap_or(0),
                &uids,
            )
            .unwrap_or(0);
            if pushed > 0 {
                pushed_local = true;
            }
            // Tags travel as IMAP keywords, diffed the same way.
            let pushed_kw = rustbird_store::condstore::push_folder_keywords(
                store,
                &mut client,
                rf,
                &local,
                &uidmap,
                &mut cond_state,
                &info,
                &uids,
            )
            .unwrap_or(0);
            if pushed_kw > 0 {
                pushed_local = true;
            }
        }
        // Reuse the SELECT we already did unless local STOREs changed the
        // folder's HIGHESTMODSEQ, so a routine sync saves a round trip.
        let selected = if pushed_local { None } else { Some(&info) };
        let _ = rustbird_store::condstore::sync_folder(
            store,
            &mut client,
            rf,
            &local,
            &mut uidmap,
            &mut cond_state,
            &uids,
            &caps,
            selected,
        );
        // Server-side removals: UIDs this folder is known to hold
        // locally that the server no longer lists (deleted or moved by
        // another client, or a stale mapping) lose their local copy.
        // CONDSTORE only covers UIDs it has modseqs for, and servers
        // without CONDSTORE had no removal detection at all. Skipped
        // when the server lists no UIDs for a non-empty folder.
        if !(uids.is_empty() && info.exists > 0) {
            remove_vanished(
                store,
                rf,
                &prefix,
                &uids,
                &mut uidmap,
                &mut cond_state,
                &mut local_locations,
            );
        }
        let mut probe = prefix.clone();
        let mut missing: Vec<u32> = Vec::new();
        for u in uids {
            probe.truncate(prefix.len());
            use std::fmt::Write as _;
            let _ = write!(probe, "{}", u);
            if !uidmap.entries.contains_key(&probe) {
                missing.push(u);
            }
        }
        // For a handful of new messages skip the size-prefetch round trip
        // and fetch the bodies directly in one command. For larger
        // backlogs prefetch RFC822.SIZE (no literals) to bound batches;
        // 16 MiB batches keep the socket busy while capping peak memory.
        const SMALL_FETCH_COUNT: usize = 16;
        const FETCH_BATCH_BYTES: u64 = 16 * 1024 * 1024;
        let sizes: std::collections::HashMap<u32, u64> = if missing.len() <= SMALL_FETCH_COUNT {
            std::collections::HashMap::new()
        } else {
            client
                .fetch_uids(&missing, "(UID FLAGS RFC822.SIZE)")?
                .iter()
                .filter_map(|m| m.uid.map(|u| (u, m.size.unwrap_or(0))))
                .collect()
        };
        for batch in rustbird_proto::batches_by_bytes(
            &missing,
            |u| sizes.get(&u).copied().unwrap_or(0),
            FETCH_BATCH_BYTES,
        ) {
            let rf_key = rf.to_string();
            let uv = info.uidvalidity.unwrap_or(0);
            let mut payload: Vec<(Vec<u8>, Flags)> = Vec::with_capacity(batch.len());
            let mut fetched: Vec<(u32, rustbird_proto::FetchedMessage)> =
                Vec::with_capacity(batch.len());
            client.fetch_uids_each(
                &batch,
                "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[])",
                |meta, reader| {
                    let Some(uid) = meta.uid else { return Ok(()) };
                    let hint = meta.size.or_else(|| sizes.get(&uid).copied()).unwrap_or(0);
                    // RFC822.SIZE is only a capacity hint; cap a hostile
                    // value so it cannot force a huge upfront allocation.
                    let cap = usize::try_from(hint).unwrap_or(0).min(64 * 1024 * 1024);
                    let mut raw = Vec::with_capacity(cap);
                    std::io::Read::read_to_end(reader, &mut raw)
                        .map_err(rustbird_proto::ProtoError::Io)?;
                    payload.push((raw, meta.flags));
                    fetched.push((uid, meta.clone()));
                    Ok(())
                },
            )?;
            let keys = store
                .add_messages_raw_owned(&local, payload)
                .map_err(|e| rustbird_proto::ProtoError::Protocol(e.to_string()))?;
            for ((uid, meta), key) in fetched.into_iter().zip(keys) {
                // Server keywords become tags before filters run, so
                // filter conditions and actions see them.
                let kws =
                    rustbird_core::tags::tag_keywords(meta.keywords.iter().map(|k| k.as_str()));
                if !kws.is_empty() {
                    let _ = store.set_tags(&key, &kws);
                }
                process_new_message(store, &acc.id, junk, rules, &local, &key, &mut counts);
                // The flags just downloaded are the baseline a
                // later local toggle is diffed against.
                cond_state.record_flags(&rf_key, uv, uid, meta.flags);
                cond_state.record_keywords(&rf_key, uv, uid, &kws);
                uidmap.entries.insert(format!("{}{}", prefix, uid), key);
            }
            // Persist progress after every batch: a dropped connection must
            // not force re-downloading (and duplicating) the whole folder.
            uidmap.save(&map_path)?;
        }
        // Persist progress per folder so a later failure cannot force a
        // re-download of everything already synced.
        uidmap.save(&map_path)?;
        let _ = cond_state.save(&cond_path);
    }
    uidmap.save(&map_path)?;
    let _ = client.logout();
    Ok(counts)
}

#[allow(clippy::too_many_arguments)]
fn flush_pop3_batch(
    store: &Store,
    client: &mut rustbird_proto::Pop3Client,
    inbox: &str,
    account: &str,
    junk: Junk,
    rules: &[FilterRule],
    delete_from_server: bool,
    map_path: &Path,
    uidmap: &mut UidMap,
    counts: &mut NewMail,
    payload: &mut Vec<(Vec<u8>, Flags)>,
    entries: &mut Vec<(u32, String)>,
) -> AppResult<()> {
    if payload.is_empty() {
        return Ok(());
    }
    let batch = std::mem::take(payload);
    let batch_entries = std::mem::take(entries);
    let keys = store.add_messages_raw_owned(inbox, batch)?;
    for ((num, uidl), key) in batch_entries.into_iter().zip(keys) {
        process_new_message(store, account, junk, rules, inbox, &key, counts);
        uidmap.entries.insert(uidl, key);
        if delete_from_server {
            let _ = client.dele(num);
        }
    }
    // Persist after each batch, like IMAP sync, so an interrupted POP3
    // download does not fetch the same messages again.
    uidmap.save(map_path)?;
    Ok(())
}

fn sync_pop3(
    store: &Store,
    profile_dir: &Path,
    acc: &Account,
    cfg: &ServerConfig,
    junk: Junk,
    rules: &[FilterRule],
    delete_from_server: bool,
) -> AppResult<NewMail> {
    require_password(cfg, "POP3", &acc.id)?;
    let inbox = account_special_folder(acc, FOLDER_INBOX);
    if !store.folder_exists(&inbox) {
        store.create_folder(&inbox)?;
    }
    let map_path = profile_dir
        .join("sync")
        .join(format!("{}-pop3.json", acc.id));
    let mut uidmap = UidMap::load(&map_path);
    let mut client = connect_pop3(cfg)?;
    authenticate_pop3(&mut client, cfg, profile_dir)?;
    let uidls = client.uidl()?;
    let mut counts = NewMail::default();
    // POP3 RETR is one message per command, but storage writes must not
    // rewrite the whole Parquet folder once per message.
    const POP3_BATCH_MESSAGES: usize = 32;
    const POP3_BATCH_BYTES: usize = 8 * 1024 * 1024;
    let mut payload: Vec<(Vec<u8>, Flags)> = Vec::new();
    let mut entries: Vec<(u32, String)> = Vec::new();
    let mut pending_bytes = 0usize;
    for (num, uidl) in &uidls {
        if uidmap.entries.contains_key(uidl) {
            continue;
        }
        let raw = client.retr(*num)?;
        pending_bytes += raw.len();
        payload.push((raw, Flags::default()));
        entries.push((*num, uidl.clone()));
        if payload.len() >= POP3_BATCH_MESSAGES || pending_bytes >= POP3_BATCH_BYTES {
            flush_pop3_batch(
                store,
                &mut client,
                &inbox,
                &acc.id,
                junk,
                rules,
                delete_from_server,
                &map_path,
                &mut uidmap,
                &mut counts,
                &mut payload,
                &mut entries,
            )?;
            pending_bytes = 0;
        }
    }
    flush_pop3_batch(
        store,
        &mut client,
        &inbox,
        &acc.id,
        junk,
        rules,
        delete_from_server,
        &map_path,
        &mut uidmap,
        &mut counts,
        &mut payload,
        &mut entries,
    )?;
    uidmap.save(&map_path)?;
    let _ = client.quit();
    Ok(counts)
}

/// Background IMAP IDLE watcher (INBOX only): one independent IDLE
/// connection per account so all mailboxes are watched concurrently. On
/// any notification it signals the caller (which runs a normal sync) and
/// reconnects/re-IDLEs. Exits when cancelled or the receiver is dropped.
pub fn watch_imap(profile_dir: &Path, profile: &Profile, tx: std::sync::mpsc::Sender<()>) {
    watch_imap_cancellable(
        profile_dir,
        profile,
        tx,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
}

/// Cancellable variant used by the desktop app so toggling push-mail off can
/// stop the per-account IDLE workers promptly.
pub fn watch_imap_cancellable(
    profile_dir: &Path,
    profile: &Profile,
    tx: std::sync::mpsc::Sender<()>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    watch_imap_cancellable_with(profile, cancel, |acc, cancel| {
        let tx = tx.clone();
        watch_imap_account_with(profile_dir, acc, cancel, |_| tx.send(()).is_ok())
    });
}

/// Account-aware variant used by the design app: reports the account whose
/// INBOX changed so only that account needs an immediate incremental sync.
pub fn watch_imap_cancellable_accounts(
    profile_dir: &Path,
    profile: &Profile,
    tx: std::sync::mpsc::Sender<String>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    watch_imap_cancellable_with(profile, cancel, |acc, cancel| {
        let tx = tx.clone();
        watch_imap_account_with(profile_dir, acc, cancel, |id| tx.send(id.to_string()).is_ok())
    });
}

fn watch_imap_cancellable_with(
    profile: &Profile,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    spawn_one: impl Fn(&Account, std::sync::Arc<std::sync::atomic::AtomicBool>) + Sync + Send,
) {
    let accounts: Vec<Account> = profile
        .accounts
        .iter()
        .filter(|a| a.imap.is_some())
        .cloned()
        .collect();
    if accounts.is_empty() {
        return;
    }
    let spawn_one = &spawn_one;
    std::thread::scope(|scope| {
        for acc in &accounts {
            let cancel = cancel.clone();
            scope.spawn(move || spawn_one(acc, cancel));
        }
    });
}

fn watch_imap_account_with(
    profile_dir: &Path,
    acc: &Account,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    notify: impl Fn(&str) -> bool,
) {
    use std::sync::atomic::Ordering;
    let Some(cfg) = &acc.imap else {
        return;
    };
    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let mut backoff = false;
        match connect_imap(cfg) {
            Ok(mut client) => {
                if authenticate_imap(&mut client, cfg, profile_dir).is_ok() {
                    let caps = client.capabilities().unwrap_or_default();
                    let selected = client.select("INBOX").ok();
                    if caps.iter().any(|c| c.eq_ignore_ascii_case("IDLE")) && selected.is_some() {
                        match client.idle(std::time::Duration::from_secs(25 * 60)) {
                            Ok(lines) if !lines.is_empty() => {
                                let _ = client.logout();
                                if !notify(&acc.id) {
                                    return;
                                }
                                continue;
                            }
                            Ok(_) => {
                                let _ = client.logout();
                            }
                            Err(_) => {
                                let _ = client.logout();
                                backoff = true;
                            }
                        }
                    } else if let Some(mut info) = selected {
                        // Fallback for servers without IDLE: poll INBOX
                        // existence on the live connection instead of
                        // waiting for the 10-minute full-sync timer.
                        loop {
                            for _ in 0..40 {
                                if cancel.load(Ordering::Relaxed) {
                                    let _ = client.logout();
                                    return;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(500));
                            }
                            match client.select("INBOX") {
                                Ok(next) => {
                                    if next.exists != info.exists {
                                        info = next;
                                        if !notify(&acc.id) {
                                            let _ = client.logout();
                                            return;
                                        }
                                    }
                                }
                                Err(_) => {
                                    backoff = true;
                                    break;
                                }
                            }
                        }
                        let _ = client.logout();
                    } else {
                        let _ = client.logout();
                        backoff = true;
                    }
                } else {
                    let _ = client.logout();
                    backoff = true;
                }
            }
            Err(_) => backoff = true,
        }
        let delay = if backoff { 30 } else { 2 };
        for _ in 0..(delay * 2) {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn vanished_uids_drop_mapping_and_local_copy() {
        let root = std::env::temp_dir().join(format!("rustbird-app-vanish-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root);
        store.init().unwrap();
        let raw = |s: &str| format!("From: a@x\r\nSubject: {}\r\n\r\nbody\r\n", s).into_bytes();
        let kept = store
            .add_message("Trash", &raw("kept"), Flags::default())
            .unwrap();
        let stale = store
            .add_message("Trash", &raw("stale"), Flags::default())
            .unwrap();
        let shared = store
            .add_message("Trash", &raw("shared"), Flags::default())
            .unwrap();
        let mut uidmap = UidMap::default();
        uidmap
            .entries
            .insert("[Gmail]/Trash#2#10".into(), kept.clone());
        // A wrong (source) UID recorded by the old COPYUID parsing.
        uidmap
            .entries
            .insert("[Gmail]/Trash#2#830".into(), stale.clone());
        // Gone here, but the same local message is still mapped elsewhere.
        uidmap
            .entries
            .insert("[Gmail]/Trash#2#831".into(), shared.clone());
        uidmap
            .entries
            .insert("[Gmail]/Trash#2#11".into(), shared.clone());
        uidmap.entries.insert("INBOX#1#830".into(), "other".into());
        let mut locations: HashMap<String, (String, Flags)> = HashMap::new();
        for k in [&kept, &stale, &shared] {
            locations.insert(k.clone(), ("Trash".into(), Flags::default()));
        }
        let mut state = rustbird_store::condstore::CondstoreState::default();
        let n = remove_vanished(
            &store,
            "[Gmail]/Trash",
            "[Gmail]/Trash#2#",
            &[10, 11],
            &mut uidmap,
            &mut state,
            &mut locations,
        );
        assert_eq!(n, 2);
        assert!(!uidmap.entries.contains_key("[Gmail]/Trash#2#830"));
        assert!(
            uidmap.entries.contains_key("INBOX#1#830"),
            "other folders untouched"
        );
        let left: Vec<String> = store
            .list_messages("Trash")
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(left.contains(&kept) && left.contains(&shared) && !left.contains(&stale));
        assert!(
            store.journal_ops().is_empty(),
            "local-only: nothing journaled"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn account_lock_is_exclusive_and_released_on_drop() {
        let dir = std::env::temp_dir().join(format!("rustbird-app-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = lock_account(&dir, "acct").expect("first lock");
        match lock_account(&dir, "acct") {
            Err(AppError::Locked(_)) => {}
            other => panic!("second lock should be refused, got {:?}", other.map(|_| ())),
        }
        // Other accounts are independent.
        let _other = lock_account(&dir, "other").expect("independent account");
        drop(first);
        lock_account(&dir, "acct").expect("re-lock after release");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_errors_are_recognized() {
        assert!(is_auth_error(&AppError::Msg(
            "IMAP sync a failed: authentication failed: LOGIN rejected: NO authentication failed"
                .into()
        )));
        assert!(is_auth_error(&AppError::Msg(
            "IMAP sync a failed: authentication failed: XOAUTH2 rejected: NO".into()
        )));
        assert!(!is_auth_error(&AppError::Msg(
            "IMAP sync a failed: IMAP NO: no such mailbox".into()
        )));
    }

    #[test]
    fn credential_hints_explain_rejected_logins() {
        let mut acc = test_account("a", None, None);
        acc.imap = Some(ServerConfig {
            host: "imap.mail.com".into(),
            port: 993,
            security: Security::Tls,
            username: "user@example.com".into(),
            password_env: None,
            password_keychain: None,
            oauth: None,
        });
        let msg =
            "IMAP sync a failed: authentication failed: LOGIN rejected: NO authentication failed";
        let hint = credential_hint(&acc, msg);
        assert!(hint.contains("app password"), "{hint}");
        assert!(hint.contains("Settings -> Accounts"), "{hint}");

        let oauth_msg =
            "IMAP sync a failed: authentication failed: XOAUTH2 rejected: a0001 NO User is authenticated but not connected";
        let hint = credential_hint(&acc, oauth_msg);
        assert!(hint.contains("re-sign in"), "{hint}");
    }

    #[test]
    fn event_lines_match_cli_output() {
        let e = SyncEvent::Mail {
            account: "a".into(),
            protocol: MailProtocol::Imap,
            new: 3,
            junk: 1,
            filtered: 0,
        };
        assert_eq!(e.to_string(), "IMAP sync a: 3 new messages (1 to Junk)");
        let e = SyncEvent::Mail {
            account: "a".into(),
            protocol: MailProtocol::Pop3,
            new: 3,
            junk: 1,
            filtered: 2,
        };
        assert_eq!(
            e.to_string(),
            "POP3 sync a: 3 new messages (2 filtered, 1 to Junk)"
        );
        let e = SyncEvent::Calendar {
            account: "a".into(),
            result: Ok(2),
        };
        assert_eq!(e.to_string(), "CalDAV a: 2 calendar change(s) applied");
    }

    fn test_account(id: &str, imap: Option<ServerConfig>, pop3: Option<ServerConfig>) -> Account {
        Account {
            id: id.to_string(),
            name: "Test Account".to_string(),
            email: "user@example.com".to_string(),
            imap,
            pop3,
            smtp: None,
            signature: None,
            sync_exclude_folders: Vec::new(),
            folder_prefix: None,
        }
    }

    fn test_server_cfg(port: u16, password_env: &str) -> ServerConfig {
        ServerConfig {
            host: "127.0.0.1".to_string(),
            port,
            security: Security::Plain,
            username: "user".to_string(),
            password_env: Some(password_env.to_string()),
            password_keychain: None,
            oauth: None,
        }
    }

    fn imap_mock_server(
        listener: std::net::TcpListener,
        commands: Arc<Mutex<Vec<String>>>,
        messages: Vec<Vec<u8>>,
    ) -> std::thread::JoinHandle<()> {
        use std::io::{BufRead, Write};
        std::thread::spawn(move || {
            let (stream, _) = match listener.accept() {
                Ok(v) => v,
                Err(_) => return,
            };
            let mut w = stream.try_clone().unwrap();
            let mut r = std::io::BufReader::new(stream);
            let _ = w.write_all(b"* OK mock IMAP ready\r\n");
            let _ = w.flush();
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let cmd = line.trim().to_string();
                let mut parts = cmd.splitn(2, ' ');
                let tag = parts.next().unwrap_or("x").to_string();
                let body = parts.next().unwrap_or("");
                let upper = body.to_ascii_uppercase();
                commands.lock().unwrap().push(body.to_string());
                if upper.starts_with("CAPABILITY") {
                    let _ = w.write_all(b"* CAPABILITY IMAP4rev1 CONDSTORE\r\n");
                    let _ = w.write_all(format!("{tag} OK CAPABILITY done\r\n").as_bytes());
                } else if upper.starts_with("LOGIN") {
                    let _ = w.write_all(format!("{tag} OK LOGIN done\r\n").as_bytes());
                } else if upper.starts_with("LIST") {
                    let _ = w.write_all(b"* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n");
                    let _ = w.write_all(format!("{tag} OK LIST done\r\n").as_bytes());
                } else if upper.starts_with("SELECT") {
                    let _ = w.write_all(
                        b"* 2 EXISTS\r\n* OK [UIDVALIDITY 7] UIDs valid\r\n* OK [HIGHESTMODSEQ 100] Highest\r\n* OK [PERMANENTFLAGS (\\Seen \\Flagged \\Answered \\*)] flags\r\n",
                    );
                    let _ =
                        w.write_all(format!("{tag} OK [READ-WRITE] SELECT done\r\n").as_bytes());
                } else if upper.starts_with("UID SEARCH") {
                    let uids: Vec<String> =
                        (0..messages.len()).map(|i| (101 + i).to_string()).collect();
                    let _ = w.write_all(
                        format!("* SEARCH {}\r\n{tag} OK SEARCH done\r\n", uids.join(" "))
                            .as_bytes(),
                    );
                } else if upper.starts_with("UID FETCH") {
                    if upper.contains("BODY.PEEK[]") || upper.contains("BODY[]") {
                        let set = body
                            .split_whitespace()
                            .nth(2)
                            .unwrap_or_default()
                            .to_string();
                        for (seq, uid_str) in set.split(',').enumerate() {
                            let Ok(uid) = uid_str.parse::<u32>() else {
                                continue;
                            };
                            let idx = uid.saturating_sub(101) as usize;
                            let Some(raw) = messages.get(idx) else {
                                continue;
                            };
                            let flags = if uid % 2 == 1 { "\\Seen" } else { "" };
                            let head = format!(
                                "* {} FETCH (UID {} FLAGS ({}) INTERNALDATE \"21-Dec-2026 10:00:00 +0000\" RFC822.SIZE {} BODY[] {{{}}}\r\n",
                                seq + 1,
                                uid,
                                flags,
                                raw.len(),
                                raw.len()
                            );
                            let _ = w.write_all(head.as_bytes());
                            let _ = w.write_all(raw);
                            let _ = w.write_all(b")\r\n");
                        }
                    }
                    let _ = w.write_all(format!("{tag} OK FETCH done\r\n").as_bytes());
                } else if upper.starts_with("LOGOUT") {
                    let _ = w.write_all(b"* BYE closing\r\n");
                    let _ = w.write_all(format!("{tag} OK LOGOUT done\r\n").as_bytes());
                    let _ = w.flush();
                    break;
                } else {
                    let _ = w.write_all(format!("{tag} OK done\r\n").as_bytes());
                }
                let _ = w.flush();
            }
        })
    }

    #[test]
    fn imap_small_batch_skips_size_prefetch_and_reuses_select() {
        let root =
            std::env::temp_dir().join(format!("rustbird-app-imap-fetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let profile_dir = root.join("profile");
        std::fs::create_dir_all(&profile_dir).unwrap();
        let store = Store::new(profile_dir.join("Mail"));
        store.init().unwrap();
        let raw_a = b"From: alice@example.com\r\nTo: user@example.com\r\nSubject: first\r\nMessage-ID: <a@example.com>\r\n\r\nfirst body\r\n".to_vec();
        let raw_b = b"From: bob@example.com\r\nTo: user@example.com\r\nSubject: second\r\nMessage-ID: <b@example.com>\r\n\r\nsecond body\r\n".to_vec();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let commands: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let server = imap_mock_server(
            listener,
            Arc::clone(&commands),
            vec![raw_a.clone(), raw_b.clone()],
        );
        let pass_var = format!("RUSTBIRD_TEST_IMAP_PASS_{}", std::process::id());
        std::env::set_var(&pass_var, "secret");
        let acc = test_account("imapfetch", Some(test_server_cfg(port, &pass_var)), None);
        let res = sync_imap(
            &store,
            &profile_dir,
            &acc,
            acc.imap.as_ref().unwrap(),
            None,
            &[],
        );
        std::env::remove_var(&pass_var);
        server.join().unwrap();
        let counts = res.expect("imap sync");
        assert_eq!(counts.new, 2, "{counts:?}");
        let inbox = account_special_folder(&acc, FOLDER_INBOX);
        let list = store.list_messages(&inbox).unwrap();
        assert_eq!(list.len(), 2);
        let raws: Vec<Vec<u8>> = list
            .iter()
            .map(|m| store.read_raw(&inbox, &m.id).unwrap())
            .collect();
        assert!(raws.iter().any(|r| r == &raw_a), "{raws:?}");
        assert!(raws.iter().any(|r| r == &raw_b));
        let seen = list.iter().find(|m| m.subject == "first").unwrap();
        assert!(seen.flags.contains(Flags::SEEN));
        assert!(list
            .iter()
            .find(|m| m.subject == "second")
            .unwrap()
            .flags
            .is_unread());
        let cmds = commands.lock().unwrap();
        let selects = cmds
            .iter()
            .filter(|c| c.to_ascii_uppercase().starts_with("SELECT"))
            .count();
        assert_eq!(selects, 1, "SELECT should be reused: {cmds:?}");
        assert!(
            !cmds
                .iter()
                .any(|c| c.starts_with("UID FETCH") && c.contains("RFC822.SIZE)")),
            "small batches must skip the size-prefetch round trip: {cmds:?}"
        );
        assert!(
            cmds.iter()
                .any(|c| c.starts_with("UID FETCH") && c.contains("BODY.PEEK[]")),
            "body fetch expected: {cmds:?}"
        );
        assert!(
            cmds.iter()
                .any(|c| c.starts_with("UID FETCH") && c.contains("RFC822.SIZE")),
            "body fetch should request RFC822.SIZE as an allocation hint: {cmds:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn pop3_mock_server(
        listener: std::net::TcpListener,
        events: Arc<Mutex<Vec<String>>>,
        count: u32,
    ) -> std::thread::JoinHandle<()> {
        use std::io::{BufRead, Write};
        std::thread::spawn(move || {
            let (stream, _) = match listener.accept() {
                Ok(v) => v,
                Err(_) => return,
            };
            let mut w = stream.try_clone().unwrap();
            let mut r = std::io::BufReader::new(stream);
            let _ = w.write_all(b"+OK mock POP3 ready\r\n");
            let _ = w.flush();
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let cmd = line.trim().to_string();
                let upper = cmd.to_ascii_uppercase();
                events.lock().unwrap().push(cmd.clone());
                if upper.starts_with("USER")
                    || upper.starts_with("PASS")
                    || upper.starts_with("DELE")
                {
                    let _ = w.write_all(b"+OK\r\n");
                } else if upper.starts_with("UIDL") {
                    let _ = w.write_all(b"+OK\r\n");
                    for i in 1..=count {
                        let _ = w.write_all(format!("{i} uidl-{i}\r\n").as_bytes());
                    }
                    let _ = w.write_all(b".\r\n");
                } else if upper.starts_with("RETR") {
                    let num: u32 = cmd
                        .split_whitespace()
                        .nth(1)
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(1);
                    let _ = w.write_all(b"+OK\r\n");
                    let body = format!(
                        "From: alice@example.com\r\nTo: user@example.com\r\nSubject: pop3 {num:02}\r\nMessage-ID: <pop{num}@example.com>\r\n\r\npop body {num}\r\n"
                    );
                    let _ = w.write_all(body.as_bytes());
                    let _ = w.write_all(b".\r\n");
                } else if upper.starts_with("QUIT") {
                    let _ = w.write_all(b"+OK bye\r\n");
                    let _ = w.flush();
                    break;
                } else {
                    let _ = w.write_all(b"+OK\r\n");
                }
                let _ = w.flush();
            }
        })
    }

    #[test]
    fn pop3_batches_storage_and_deletes_with_progress_persisted() {
        let root =
            std::env::temp_dir().join(format!("rustbird-app-pop3-fetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let profile_dir = root.join("profile");
        std::fs::create_dir_all(&profile_dir).unwrap();
        let store = Store::new(profile_dir.join("Mail"));
        store.init().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let total = 35u32;
        let server = pop3_mock_server(listener, Arc::clone(&events), total);
        let pass_var = format!("RUSTBIRD_TEST_POP3_PASS_{}", std::process::id());
        std::env::set_var(&pass_var, "secret");
        let acc = test_account("popfetch", None, Some(test_server_cfg(port, &pass_var)));
        let res = sync_pop3(
            &store,
            &profile_dir,
            &acc,
            acc.pop3.as_ref().unwrap(),
            None,
            &[],
            true,
        );
        std::env::remove_var(&pass_var);
        server.join().unwrap();
        let counts = res.expect("pop3 sync");
        assert_eq!(counts.new, total as usize, "{counts:?}");
        let inbox = account_special_folder(&acc, FOLDER_INBOX);
        let list = store.list_messages(&inbox).unwrap();
        assert_eq!(list.len(), total as usize);
        let map = UidMap::load(&profile_dir.join("sync").join("popfetch-pop3.json"));
        assert_eq!(map.entries.len(), total as usize);
        for i in 1..=total {
            assert!(map.entries.contains_key(&format!("uidl-{i}")));
        }
        let ev = events.lock().unwrap();
        let retr33 = ev.iter().position(|e| e == "RETR 33").unwrap();
        let dele1 = ev.iter().position(|e| e == "DELE 1").unwrap();
        let dele32 = ev.iter().position(|e| e == "DELE 32").unwrap();
        let dele33 = ev.iter().position(|e| e == "DELE 33").unwrap();
        let retr35 = ev.iter().position(|e| e == "RETR 35").unwrap();
        assert!(
            dele1 < retr33 && dele32 < retr33,
            "first 32 messages should be flushed as one batch before RETR 33: {ev:?}"
        );
        assert!(
            retr35 < dele33,
            "last partial batch should flush after all retrievals: {ev:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
