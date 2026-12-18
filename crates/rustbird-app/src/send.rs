// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's nsIMsgSend /
// nsIMsgCompDeliverMode (MPL-2.0); see NOTICE.

//! Deliver or file a composed message: SMTP send + copy to Sent, save
//! as draft, or queue in the Outbox (Send Later). Thunderbird
//! equivalent: nsIMsgSend / nsIMsgCompDeliverMode.

use crate::{AppError, AppResult};
use rustbird_core::*;
use rustbird_proto::{authenticate_imap, authenticate_smtp, connect_imap, connect_smtp};
use rustbird_store::{Store, UidMap};
use std::path::Path;

/// Result of a successful SMTP send.
#[derive(Clone, Debug)]
pub struct Sent {
    /// Server's reply to DATA (often a queue id).
    pub server_reply: String,
    /// Maildir key of the copy filed in Sent.
    pub sent_key: String,
}

/// Envelope recipients: To + Cc + Bcc addresses.
fn envelope_recipients(msg: &ComposeMessage) -> Vec<String> {
    msg.to
        .iter()
        .chain(msg.cc.iter())
        .chain(msg.bcc.iter())
        .map(|a| a.email.clone())
        .collect()
}

/// Send `raw` (built from `msg`) through the account's SMTP server and
/// file a copy in Sent.
pub fn send_message(
    store: &Store,
    profile_dir: &Path,
    account: &Account,
    msg: &ComposeMessage,
    raw: &[u8],
) -> AppResult<Sent> {
    crate::backup::load_profile_env(profile_dir);
    let Some(smtp) = &account.smtp else {
        return Err(AppError::Msg(
            "account has no SMTP server configured".into(),
        ));
    };
    let mut client = connect_smtp(smtp)?;
    client.ehlo("rustbird.local")?;
    if smtp.oauth.is_some() || !smtp.username.is_empty() {
        authenticate_smtp(&mut client, smtp, profile_dir)?;
    }
    client.mail_from(&account.email)?;
    for r in envelope_recipients(msg) {
        client.rcpt_to(&r)?;
    }
    let server_reply = client.data(raw)?.trim().to_string();
    let _ = client.quit();
    let sent_folder = account_special_folder(account, FOLDER_SENT);
    let sent_key = file_in(store, &sent_folder, raw, Flags::SEEN)?;
    append_to_imap(
        profile_dir,
        account,
        &sent_folder,
        &sent_key,
        raw,
        Flags::SEEN,
    );
    Ok(Sent {
        server_reply,
        sent_key,
    })
}

/// Save as a draft; returns the Maildir key. When an IMAP account
/// is given, the draft is also APPENDed to the server Drafts
/// folder (best-effort, see `append_to_imap`).
pub fn save_draft(
    store: &Store,
    profile_dir: &Path,
    account: Option<&Account>,
    raw: &[u8],
) -> AppResult<String> {
    let folder = account
        .map(|a| account_special_folder(a, FOLDER_DRAFTS))
        .unwrap_or_else(|| FOLDER_DRAFTS.to_string());
    let key = file_in(store, &folder, raw, Flags::DRAFT | Flags::SEEN)?;
    if let Some(acc) = account {
        append_to_imap(
            profile_dir,
            acc,
            &folder,
            &key,
            raw,
            Flags::SEEN | Flags::DRAFT,
        );
    }
    Ok(key)
}

/// APPEND the just-filed local Sent/Drafts copy to the server so
/// other clients see it. Best-effort by design: SMTP delivery (for
/// Sent) has already happened, so any IMAP failure — including the
/// per-account sync lock being held by a running sync, whose UID
/// map rewrite we must not race — leaves the local copy only
/// (a later sync may then download a second server copy if the
/// APPEND actually landed). On success the new UID is registered
/// in the account UID map + flag baseline under the sync lock.
fn append_to_imap(
    profile_dir: &Path,
    account: &Account,
    local_folder: &str,
    key: &str,
    raw: &[u8],
    flags: Flags,
) {
    let Some(cfg) = &account.imap else { return };
    let Ok(_lock) = crate::sync::lock_account(profile_dir, &account.id) else {
        return;
    };
    let Ok(mut client) = connect_imap(cfg) else {
        return;
    };
    if authenticate_imap(&mut client, cfg, profile_dir).is_err() {
        return;
    }
    let remote_list: Vec<String> = client
        .list_folders_detailed()
        .unwrap_or_default()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    let Some(remote) = rustbird_store::condstore::resolve_remote_folder_in(
        local_folder,
        &account.folder_prefix(),
        &remote_list,
        Some(&mut client),
    ) else {
        return;
    };
    let pair = client.append(&remote, raw, flags).unwrap_or(None);
    let _ = client.logout();
    let Some((uv, uid)) = pair else { return };
    let map_path = profile_dir
        .join("sync")
        .join(format!("{}-imap.json", account.id));
    let mut uidmap = UidMap::load(&map_path);
    uidmap
        .entries
        .insert(format!("{}#{}#{}", remote, uv, uid), key.to_string());
    let _ = uidmap.save(&map_path);
    let cond_path = profile_dir
        .join("sync")
        .join(format!("{}-condstore.json", account.id));
    let mut state = rustbird_store::condstore::CondstoreState::load(&cond_path);
    state.record_flags(&remote, uv, uid, flags);
    let _ = state.save(&cond_path);
}

/// Queue in the account's Outbox for Send Later; returns the Maildir key.
pub fn queue_outbox(store: &Store, account: &Account, raw: &[u8]) -> AppResult<String> {
    let folder = account_special_folder(account, FOLDER_OUTBOX);
    file_in(store, &folder, raw, Flags::SEEN)
}

fn file_in(store: &Store, folder: &str, raw: &[u8], flags: Flags) -> AppResult<String> {
    if !store.folder_exists(folder) {
        store.create_folder(folder)?;
    }
    Ok(store.add_message(folder, raw, flags)?)
}
