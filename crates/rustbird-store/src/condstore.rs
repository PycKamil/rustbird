// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// CONDSTORE/QRESYNC flag-sync behaviour modelled on Mozilla
// Thunderbird's IMAP handling (mailnews/imap/) (MPL-2.0); see NOTICE.

//! CONDSTORE/QRESYNC flag synchronization state and application.
//!
//! Per-account state (`sync/<account>-condstore.json`) remembers each
//! folder's UIDVALIDITY, HIGHESTMODSEQ, and per-UID modseqs. On sync,
//! when the server advertises CONDSTORE, flag changes made elsewhere
//! are applied locally without re-downloading bodies: QRESYNC when
//! previous state exists (vanished + changed in one SELECT), else a
//! CONDSTORE highest-modseq shortcut and an explicit UID FETCH of
//! (FLAGS MODSEQ) for known UIDs. Best-effort by design: callers
//! ignore errors and fall back to the plain incremental sync.

use rustbird_core::*;
use rustbird_proto::ImapClient;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::{Store, StoreError, StoreResult, UidMap};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CondstoreState {
    #[serde(default)]
    pub(crate) folders: HashMap<String, FolderModseqs>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct FolderModseqs {
    #[serde(default)]
    pub uidvalidity: u32,
    #[serde(default)]
    pub highest_modseq: u64,
    #[serde(default)]
    pub modseqs: HashMap<u32, u64>,
}

impl CondstoreState {
    pub fn load(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }
    pub fn save(&self, path: &Path) -> StoreResult<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_atomic(path, &serde_json::to_vec_pretty(self).unwrap())?;
        Ok(())
    }
}

fn proto_err(e: rustbird_proto::ProtoError) -> StoreError {
    StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        e.to_string(),
    ))
}

fn has_cap(caps: &[String], want: &str) -> bool {
    caps.iter().any(|c| c.eq_ignore_ascii_case(want))
}

/// Apply server-side flag changes/vanishes for one folder.
/// `current_uids` is the folder's full UID list from SEARCH ALL.
/// Returns (flags_changed, vanished_removed).
#[allow(clippy::too_many_arguments)]
pub fn sync_folder(
    store: &Store,
    client: &mut ImapClient,
    remote: &str,
    local: &str,
    uidmap: &mut UidMap,
    state: &mut CondstoreState,
    current_uids: &[u32],
    caps: &[String],
) -> StoreResult<(usize, usize)> {
    if !has_cap(caps, "CONDSTORE") {
        return Ok((0, 0));
    }
    let prev = state.folders.get(remote).cloned();
    if has_cap(caps, "QRESYNC") {
        if let Some(prev) = &prev {
            if !prev.modseqs.is_empty() {
                let known_max = *prev.modseqs.keys().max().unwrap();
                if let Ok((info, delta)) =
                    client.select_qresync(remote, prev.uidvalidity, known_max, prev.highest_modseq)
                {
                    if info.uidvalidity == Some(prev.uidvalidity) {
                        let prefix = format!("{}#{}#", remote, prev.uidvalidity);
                        let mut changed = 0usize;
                        let mut vanished = 0usize;
                        let mut modseqs = prev.modseqs.clone();
                        for uid in &delta.vanished {
                            modseqs.remove(uid);
                            if let Some(key) = uidmap.entries.remove(&format!("{}{}", prefix, uid))
                            {
                                let _ = store.expunge_message(local, &key);
                                vanished += 1;
                            }
                        }
                        for fm in &delta.changed {
                            if let (Some(uid), Some(ms)) = (fm.uid, fm.modseq) {
                                modseqs.insert(uid, ms);
                                if let Some(key) =
                                    uidmap.entries.get(&format!("{}{}", prefix, uid)).cloned()
                                {
                                    let _ = store.set_flags(local, &key, fm.flags);
                                    changed += 1;
                                }
                            }
                        }
                        state.folders.insert(
                            remote.to_string(),
                            FolderModseqs {
                                uidvalidity: prev.uidvalidity,
                                highest_modseq: info.highest_modseq.unwrap_or(prev.highest_modseq),
                                modseqs,
                            },
                        );
                        return Ok((changed, vanished));
                    }
                }
                // QRESYNC failed or UIDVALIDITY changed: CONDSTORE path below.
            }
        }
    }

    let info = client.select_condstore(remote).map_err(proto_err)?;
    let Some(uidvalidity) = info.uidvalidity else {
        return Ok((0, 0));
    };
    if let Some(p) = &prev {
        if p.uidvalidity == uidvalidity && info.highest_modseq == Some(p.highest_modseq) {
            return Ok((0, 0));
        }
    }
    let prefix = format!("{}#{}#", remote, uidvalidity);
    let same_validity = prev.as_ref().is_some_and(|p| p.uidvalidity == uidvalidity);
    let mut modseqs: HashMap<u32, u64> = if same_validity {
        prev.as_ref().unwrap().modseqs.clone()
    } else {
        HashMap::new()
    };
    let known: Vec<u32> = current_uids
        .iter()
        .copied()
        .filter(|u| uidmap.entries.contains_key(&format!("{}{}", prefix, u)))
        .collect();
    let mut changed = 0usize;
    for chunk in known.chunks(500) {
        for (uid, flags, ms) in client.fetch_modseqs(chunk).map_err(proto_err)? {
            if modseqs.get(&uid) != Some(&ms) {
                if let Some(key) = uidmap.entries.get(&format!("{}{}", prefix, uid)).cloned() {
                    let _ = store.set_flags(local, &key, flags);
                    changed += 1;
                }
            }
            modseqs.insert(uid, ms);
        }
    }
    let mut vanished = 0usize;
    if same_validity {
        let current: HashSet<u32> = current_uids.iter().copied().collect();
        let gone: Vec<u32> = modseqs
            .keys()
            .filter(|u| !current.contains(u))
            .copied()
            .collect();
        for uid in gone {
            modseqs.remove(&uid);
            if let Some(key) = uidmap.entries.remove(&format!("{}{}", prefix, uid)) {
                let _ = store.expunge_message(local, &key);
                vanished += 1;
            }
        }
    }
    let highest = info
        .highest_modseq
        .unwrap_or_else(|| modseqs.values().max().copied().unwrap_or(0));
    state.folders.insert(
        remote.to_string(),
        FolderModseqs {
            uidvalidity,
            highest_modseq: highest,
            modseqs,
        },
    );
    Ok((changed, vanished))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_roundtrip() {
        let dir =
            std::env::temp_dir().join(format!("rustbird-condstore-test-{}", std::process::id()));
        let path = dir.join("state.json");
        let mut s = CondstoreState::default();
        s.folders.insert(
            "INBOX".into(),
            FolderModseqs {
                uidvalidity: 42,
                highest_modseq: 99,
                modseqs: [(101, 700), (102, 701)].into_iter().collect(),
            },
        );
        s.save(&path).unwrap();
        let loaded = CondstoreState::load(&path);
        assert_eq!(loaded.folders["INBOX"].highest_modseq, 99);
        assert_eq!(loaded.folders["INBOX"].modseqs[&101], 700);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
