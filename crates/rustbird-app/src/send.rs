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
use rustbird_proto::{authenticate_smtp, connect_smtp};
use rustbird_store::Store;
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
    let sent_key = file_in(store, FOLDER_SENT, raw, Flags::SEEN)?;
    Ok(Sent {
        server_reply,
        sent_key,
    })
}

/// Save as a draft; returns the Maildir key.
pub fn save_draft(store: &Store, raw: &[u8]) -> AppResult<String> {
    file_in(store, FOLDER_DRAFTS, raw, Flags::DRAFT | Flags::SEEN)
}

/// Queue in the Outbox for Send Later; returns the Maildir key.
pub fn queue_outbox(store: &Store, raw: &[u8]) -> AppResult<String> {
    file_in(store, FOLDER_OUTBOX, raw, Flags::SEEN)
}

fn file_in(store: &Store, folder: &str, raw: &[u8], flags: Flags) -> AppResult<String> {
    if !store.folder_exists(folder) {
        store.create_folder(folder)?;
    }
    Ok(store.add_message(folder, raw, flags)?)
}
