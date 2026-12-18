// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's mailnews service layer
// (nsIMsgAccountManager, nsIMsgSend, nsIMsgFolder::GetNewMessages)
// (MPL-2.0); see NOTICE.

//! Rustbird use-case layer.
//!
//! The engine crates (core/mime/store/proto/calendar) know *how* to talk
//! IMAP or write Maildir; this crate owns *what the app does* with them —
//! sync every account, deliver a composed message, provision a Gmail
//! account — so the CLI, TUI, GUI and MCP frontends call one
//! implementation instead of each carrying a copy. Thunderbird
//! equivalent: the mailnews service layer (nsIMsgAccountManager,
//! nsIMsgSend, nsIMsgFolder::GetNewMessages) that its UI calls.
//!
//! Frontends only parse input and render output: progress arrives
//! through callbacks / return values, never stdout.

pub mod accounts;
pub mod backup;
pub mod compose;
pub mod send;
pub mod sync;
pub mod thunderbird;
pub mod thunderbird_creds;

use rustbird_proto::ProtoError;
use rustbird_store::StoreError;

#[derive(Debug)]
pub enum AppError {
    Proto(ProtoError),
    Store(StoreError),
    Io(std::io::Error),
    /// Another process (CLI cron job vs. GUI) is syncing this account.
    Locked(String),
    Msg(String),
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppError::Proto(e) => write!(f, "{}", e),
            AppError::Store(e) => write!(f, "{}", e),
            AppError::Io(e) => write!(f, "{}", e),
            AppError::Locked(m) | AppError::Msg(m) => write!(f, "{}", m),
        }
    }
}

impl std::error::Error for AppError {}
impl From<ProtoError> for AppError {
    fn from(e: ProtoError) -> Self {
        AppError::Proto(e)
    }
}
impl From<StoreError> for AppError {
    fn from(e: StoreError) -> Self {
        AppError::Store(e)
    }
}
impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        AppError::Io(e)
    }
}

pub type AppResult<T> = Result<T, AppError>;
