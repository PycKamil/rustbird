// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// CONDSTORE/QRESYNC flag-sync behaviour modelled on Mozilla
// Thunderbird's IMAP handling (mailnews/imap/) (MPL-2.0); see NOTICE.

//! CONDSTORE/QRESYNC flag synchronization state and application.
//!
//! Per-account state (`sync/<account>-condstore.json`) remembers each
//! folder's UIDVALIDITY, HIGHESTMODSEQ, per-UID modseqs, and the
//! per-UID flags as of the last successful sync (the baseline for
//! detecting local flag changes). On sync, local flag changes are
//! pushed to the server first ([`push_folder_flags`]: local vs
//! baseline, sent as `+FLAGS.SILENT`/`-FLAGS.SILENT` diffs — local
//! wins a both-sides conflict), then, when the server advertises
//! CONDSTORE, flag changes made elsewhere are applied locally
//! without re-downloading bodies: QRESYNC when previous state
//! exists (vanished + changed in one SELECT), else a CONDSTORE
//! highest-modseq shortcut and an explicit UID FETCH of
//! (FLAGS MODSEQ) for known UIDs. Best-effort by design: callers
//! ignore errors and fall back to the plain incremental sync.

use rustbird_core::*;
use rustbird_proto::{ImapClient, StoreMode};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::{OutboundOp, Store, StoreError, StoreResult, UidMap};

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
    /// Syncable flags (SEEN/ANSWERED/FLAGGED bits) per UID as of the
    /// last sync: the baseline proving a local flag difference is a
    /// local change, not a not-yet-pulled server change.
    #[serde(default)]
    pub flags: HashMap<u32, u32>,
    /// Tag keywords per UID as of the last sync (same role as
    /// `flags`, for [`push_folder_keywords`] and the pull merge). A
    /// UID without an entry has no baseline yet.
    #[serde(default)]
    pub keywords: HashMap<u32, Vec<String>>,
}

/// Flags replicated both ways. \Deleted/\Draft stay local-only
/// (Trash/Drafts are modelled as folders, not flag toggles).
const SYNCABLE_BITS: u32 = Flags::SEEN.0 | Flags::ANSWERED.0 | Flags::FLAGGED.0;

fn syncable_flags(f: Flags) -> Flags {
    Flags(f.0 & SYNCABLE_BITS)
}

impl CondstoreState {
    pub fn load(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }
    /// Record `flags` as the last-synced baseline for one UID (used
    /// when a message is first downloaded, so a later local toggle
    /// is attributable). A UIDVALIDITY change resets the folder.
    pub fn record_flags(&mut self, remote: &str, uidvalidity: u32, uid: u32, flags: Flags) {
        let entry = self.folders.entry(remote.to_string()).or_default();
        if entry.uidvalidity != uidvalidity {
            entry.uidvalidity = uidvalidity;
            entry.highest_modseq = 0;
            entry.modseqs.clear();
            entry.flags.clear();
            entry.keywords.clear();
        }
        entry.flags.insert(uid, syncable_flags(flags).0);
    }

    /// Record the tag keywords a just-downloaded message carried on
    /// the server as its keyword baseline. Call after
    /// [`CondstoreState::record_flags`] for the same UID.
    pub fn record_keywords(&mut self, remote: &str, uidvalidity: u32, uid: u32, kws: &[String]) {
        let entry = self.folders.entry(remote.to_string()).or_default();
        if entry.uidvalidity != uidvalidity {
            return;
        }
        entry.keywords.insert(uid, tags::normalize_tags(kws));
    }

    /// Drop all tracked state for one UID (after a server-side
    /// move/delete executed from the outbound journal).
    pub fn forget(&mut self, remote: &str, uid: u32) {
        if let Some(e) = self.folders.get_mut(remote) {
            e.flags.remove(&uid);
            e.modseqs.remove(&uid);
            e.keywords.remove(&uid);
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

/// Push local flag changes for one folder to the server. The folder
/// must be SELECTed (read-write) by the caller. For every known UID
/// whose local syncable flags differ from the recorded baseline,
/// the diff is sent as `UID STORE … +FLAGS.SILENT/-FLAGS.SILENT`
/// (grouped by identical diff, chunked); custom/unknown server
/// flags are preserved. UIDs without a baseline (state predates
/// flag baselines, or the message was filed locally before first
/// sync) are bootstrapped by fetching their current server flags:
/// the local side then wins the diff, which is exactly the pending
/// read-in-Rustbird case. The baseline is updated only for UIDs
/// whose STORE succeeded (bootstrap entries count as observed
/// server truth even when nothing is pushed), and pruned to UIDs
/// still present on the server. Best-effort per group: a failed
/// STORE leaves that group's baseline untouched for the next sync
/// and does not stop other groups. Returns UIDs pushed.
#[allow(clippy::too_many_arguments)]
pub fn push_folder_flags(
    store: &Store,
    client: &mut ImapClient,
    remote: &str,
    local: &str,
    uidmap: &UidMap,
    state: &mut CondstoreState,
    uidvalidity: u32,
    current_uids: &[u32],
) -> StoreResult<usize> {
    let local_flags = store.flags_by_key(local)?;
    let prefix = format!("{}#{}#", remote, uidvalidity);
    let mut baseline: HashMap<u32, u32> = match state.folders.get(remote) {
        Some(e) if e.uidvalidity == uidvalidity => e.flags.clone(),
        _ => HashMap::new(),
    };
    // (uid, local syncable flags) for every UID we hold locally.
    let mut known: Vec<(u32, Flags)> = Vec::new();
    for &uid in current_uids {
        let Some(key) = uidmap.entries.get(&format!("{}{}", prefix, uid)) else {
            continue;
        };
        if let Some(f) = local_flags.get(key) {
            known.push((uid, syncable_flags(*f)));
        }
    }
    // Bootstrap missing baselines from the server's current flags.
    let missing: Vec<u32> = known
        .iter()
        .filter(|(uid, _)| !baseline.contains_key(uid))
        .map(|(uid, _)| *uid)
        .collect();
    for chunk in missing.chunks(500) {
        let fetched = client.fetch_uids(chunk, "(UID FLAGS)").map_err(proto_err)?;
        for m in fetched {
            if let Some(uid) = m.uid {
                baseline.insert(uid, syncable_flags(m.flags).0);
            }
        }
    }
    for (uid, local) in &known {
        baseline.entry(*uid).or_insert(local.0);
    }
    // Group by identical (adds, removes) diff.
    let mut groups: HashMap<(u32, u32), Vec<(u32, Flags)>> = HashMap::new();
    for (uid, local) in &known {
        let base = Flags(baseline[uid]);
        let adds = Flags(local.0 & !base.0);
        let removes = Flags(base.0 & !local.0 & SYNCABLE_BITS);
        if adds.0 != 0 || removes.0 != 0 {
            groups
                .entry((adds.0, removes.0))
                .or_default()
                .push((*uid, *local));
        }
    }
    let mut pushed = 0usize;
    for ((adds, removes), members) in &groups {
        let adds = Flags(*adds);
        let removes = Flags(*removes);
        let uids: Vec<u32> = members.iter().map(|(u, _)| *u).collect();
        let local_by_uid: HashMap<u32, Flags> = members.iter().copied().collect();
        for chunk in uids.chunks(500) {
            let add_ok = adds.0 == 0 || client.uid_store(chunk, StoreMode::Add, adds).is_ok();
            let remove_ok =
                removes.0 == 0 || client.uid_store(chunk, StoreMode::Remove, removes).is_ok();
            if add_ok && remove_ok {
                for uid in chunk {
                    baseline.insert(*uid, local_by_uid[uid].0);
                    pushed += 1;
                }
            }
        }
    }
    let current: HashSet<u32> = current_uids.iter().copied().collect();
    baseline.retain(|uid, _| current.contains(uid));
    let entry = state.folders.entry(remote.to_string()).or_default();
    if entry.uidvalidity != uidvalidity {
        // Stale-UIDVALIDITY modseqs must not survive into the
        // CONDSTORE pull that follows this push.
        entry.uidvalidity = uidvalidity;
        entry.highest_modseq = 0;
        entry.modseqs.clear();
        entry.keywords.clear();
    }
    entry.flags = baseline;
    Ok(pushed)
}

fn ci_contains(list: &[String], k: &str) -> bool {
    list.iter().any(|t| t.eq_ignore_ascii_case(k))
}

/// Three-way tag merge for a server-side keyword change: keywords
/// the server dropped since `base` leave `local`, keywords it added
/// join; local-only changes are kept. With an empty `base` (no
/// baseline yet) this is the union, so a first sync never removes a
/// tag.
pub fn merge_server_keywords(local: &[String], base: &[String], server: &[String]) -> Vec<String> {
    let mut out: Vec<String> = local
        .iter()
        .filter(|t| !(ci_contains(base, t) && !ci_contains(server, t)))
        .cloned()
        .collect();
    for k in server {
        if !ci_contains(base, k) && !ci_contains(&out, k) {
            out.push(k.clone());
        }
    }
    tags::normalize_tags(&out)
}

/// Apply one server FETCH's keywords to the local message `key` and
/// return the new baseline for its UID.
fn pull_keywords(
    store: &Store,
    key: &str,
    base: Option<&Vec<String>>,
    raw: &[String],
) -> Vec<String> {
    let server = tags::normalize_tags(&tags::tag_keywords(raw.iter().map(|s| s.as_str())));
    let local = store.tags_of(key);
    let merged = merge_server_keywords(&local, base.map(|b| b.as_slice()).unwrap_or(&[]), &server);
    if merged != local {
        let _ = store.set_tags(key, &merged);
    }
    server
}

/// Push local tag changes for one folder as IMAP keywords (folder
/// SELECTed read-write by the caller; run after
/// [`push_folder_flags`]). Mirrors the flag push: local tags vs the
/// keyword baseline, sent as grouped `+FLAGS.SILENT`/`-FLAGS.SILENT`
/// keyword diffs. Keywords the server will not keep (absent from
/// PERMANENTFLAGS without `\*`) are not sent and stay local-only.
/// UIDs with no baseline are bootstrapped from the server's current
/// keywords, merged into the local tags (union: never removes).
/// Returns UIDs pushed.
#[allow(clippy::too_many_arguments)]
pub fn push_folder_keywords(
    store: &Store,
    client: &mut ImapClient,
    remote: &str,
    local: &str,
    uidmap: &UidMap,
    state: &mut CondstoreState,
    info: &rustbird_proto::SelectInfo,
    current_uids: &[u32],
) -> StoreResult<usize> {
    let uidvalidity = info.uidvalidity.unwrap_or(0);
    let local_keys = store.flags_by_key(local)?;
    let prefix = format!("{}#{}#", remote, uidvalidity);
    let mut baseline: HashMap<u32, Vec<String>> = match state.folders.get(remote) {
        Some(e) if e.uidvalidity == uidvalidity => e.keywords.clone(),
        _ => HashMap::new(),
    };
    let mut known: Vec<(u32, String)> = Vec::new();
    for &uid in current_uids {
        let Some(key) = uidmap.entries.get(&format!("{}{}", prefix, uid)) else {
            continue;
        };
        if local_keys.contains_key(key) {
            known.push((uid, key.clone()));
        }
    }
    let missing: Vec<u32> = known
        .iter()
        .filter(|(uid, _)| !baseline.contains_key(uid))
        .map(|(uid, _)| *uid)
        .collect();
    if !missing.is_empty() {
        let key_of: HashMap<u32, &String> = known.iter().map(|(u, k)| (*u, k)).collect();
        for chunk in missing.chunks(500) {
            let fetched = client.fetch_uids(chunk, "(UID FLAGS)").map_err(proto_err)?;
            for m in fetched {
                let Some(uid) = m.uid else { continue };
                if let Some(key) = key_of.get(&uid) {
                    let server = pull_keywords(store, key, None, &m.keywords);
                    baseline.insert(uid, server);
                }
            }
        }
    }
    let tag_map = store.tag_map();
    // Group by identical (adds, removes) keyword diff.
    let mut groups: HashMap<(Vec<String>, Vec<String>), Vec<u32>> = HashMap::new();
    for (uid, key) in &known {
        let Some(base) = baseline.get(uid) else {
            continue;
        };
        let local_tags = tag_map.get(key).cloned().unwrap_or_default();
        let adds: Vec<String> = local_tags
            .iter()
            .filter(|t| !ci_contains(base, t) && info.allows_keyword(t))
            .cloned()
            .collect();
        let removes: Vec<String> = base
            .iter()
            .filter(|t| !ci_contains(&local_tags, t))
            .cloned()
            .collect();
        if !adds.is_empty() || !removes.is_empty() {
            groups.entry((adds, removes)).or_default().push(*uid);
        }
    }
    let mut pushed = 0usize;
    for ((adds, removes), uids) in &groups {
        for chunk in uids.chunks(500) {
            let add_ok = adds.is_empty()
                || client
                    .uid_store_keywords(chunk, StoreMode::Add, adds)
                    .is_ok();
            let remove_ok = removes.is_empty()
                || client
                    .uid_store_keywords(chunk, StoreMode::Remove, removes)
                    .is_ok();
            if add_ok && remove_ok {
                for uid in chunk {
                    let mut b: Vec<String> = baseline[uid]
                        .iter()
                        .filter(|t| !ci_contains(removes, t))
                        .cloned()
                        .collect();
                    b.extend(adds.iter().cloned());
                    baseline.insert(*uid, tags::normalize_tags(&b));
                    pushed += 1;
                }
            }
        }
    }
    let current: HashSet<u32> = current_uids.iter().copied().collect();
    baseline.retain(|uid, _| current.contains(uid));
    let entry = state.folders.entry(remote.to_string()).or_default();
    if entry.uidvalidity != uidvalidity {
        // Same reset as the flag push: nothing from the old
        // UIDVALIDITY may survive.
        entry.uidvalidity = uidvalidity;
        entry.highest_modseq = 0;
        entry.modseqs.clear();
        entry.flags.clear();
    }
    entry.keywords = baseline;
    Ok(pushed)
}

/// Parse a uidmap entry key `<remote>#<uidvalidity>#<uid>`.
fn parse_uid_entry(entry: &str) -> Option<(String, u32, u32)> {
    let (rest, uid) = entry.rsplit_once('#')?;
    let (remote, uv) = rest.rsplit_once('#')?;
    Some((remote.to_string(), uv.parse().ok()?, uid.parse().ok()?))
}

/// Find the (remote folder, uidvalidity, uid) tracking `key`, if any.
fn reverse_lookup(uidmap: &UidMap, key: &str) -> Option<(String, u32, u32)> {
    uidmap
        .entries
        .iter()
        .find(|(_, v)| v.as_str() == key)
        .and_then(|(k, _)| parse_uid_entry(k))
}

/// Resolve a local folder name to a remote folder name using the
/// server's folder list: exact local-name match first (handles
/// `[Gmail]/Trash` → itself), then special-folder equivalence
/// (local `Trash` → `[Gmail]/Trash`, local `Junk` → `[Gmail]/Spam`,
/// local `Inbox` → `INBOX`). With a client, falls back to creating
/// the identity-named remote folder; without one, `None`.
pub fn resolve_remote_folder(
    local_name: &str,
    remote_list: &[String],
    create_client: Option<&mut ImapClient>,
) -> Option<String> {
    resolve_remote_folder_in(local_name, "", remote_list, create_client)
}

/// Account-aware variant of [`resolve_remote_folder`]: strips the
/// account's local folder namespace prefix (`<prefix>/`) before matching
/// remote names and special folders.
pub fn resolve_remote_folder_in(
    local_name: &str,
    account_prefix: &str,
    remote_list: &[String],
    mut create_client: Option<&mut ImapClient>,
) -> Option<String> {
    let stripped = if account_prefix.is_empty() {
        local_name
    } else {
        strip_account_prefix(local_name, account_prefix)
    };
    if let Some(rf) = remote_list.iter().find(|rf| {
        let lf = local_folder_for_remote(rf);
        lf.eq_ignore_ascii_case(stripped) || lf.eq_ignore_ascii_case(local_name)
    }) {
        return Some(rf.clone());
    }
    if let Some(sp) = special_folder(stripped) {
        if let Some(rf) = remote_list.iter().find(|rf| special_folder(rf) == Some(sp)) {
            return Some(rf.clone());
        }
    }
    let candidate = if stripped.eq_ignore_ascii_case(FOLDER_INBOX) {
        "INBOX".to_string()
    } else {
        stripped.to_string()
    };
    if let Some(client) = create_client.as_mut() {
        let _ = client.create_folder(&candidate);
        Some(candidate)
    } else if remote_list
        .iter()
        .any(|rf| rf.eq_ignore_ascii_case(&candidate))
    {
        Some(candidate)
    } else {
        None
    }
}

/// EXPUNGE only `uids` where UIDPLUS is advertised; otherwise fall
/// back to plain EXPUNGE (the caller has just \Deleted-flagged
/// exactly these UIDs in the selected folder).
fn expunge_uids(client: &mut ImapClient, caps: &[String], uids: &[u32]) -> StoreResult<()> {
    if has_cap(caps, "UIDPLUS") {
        client.uid_expunge(uids).map_err(proto_err)
    } else {
        client.expunge().map_err(proto_err)
    }
}

/// Locate a moved message's new UID by Message-ID search in the
/// destination folder (fallback when the server sends no COPYUID).
/// Always reselects `src_remote` before returning.
fn find_dst_uid(
    client: &mut ImapClient,
    dst_remote: &str,
    src_remote: &str,
    store: &Store,
    dst_local: &str,
    key: &str,
    uidmap: &UidMap,
) -> Option<(u32, u32)> {
    let mid = store.read_message(dst_local, key).ok()?.message_id?;
    let mid = mid.trim().trim_matches(['<', '>']);
    if mid.is_empty() || mid.contains(char::is_whitespace) {
        return None;
    }
    let info = client.select(dst_remote).ok()?;
    let uv = info.uidvalidity.unwrap_or(0);
    let found = client
        .search_uids(&format!("HEADER Message-ID {}", mid))
        .unwrap_or_default();
    let _ = client.select(src_remote);
    found
        .into_iter()
        .find(|u| {
            !uidmap
                .entries
                .contains_key(&format!("{}#{}#{}", dst_remote, uv, u))
        })
        .map(|u| (uv, u))
}

/// Move one UID to `dst_remote`: UID MOVE when advertised, else
/// COPY + \Deleted + expunge. Returns the destination
/// (uidvalidity, uid) when known.
#[allow(clippy::too_many_arguments)]
fn server_move(
    client: &mut ImapClient,
    caps: &[String],
    uid: u32,
    src_remote: &str,
    dst_remote: &str,
    store: &Store,
    dst_local: &str,
    key: &str,
    uidmap: &UidMap,
) -> StoreResult<Option<(u32, u32)>> {
    let mut moved = false;
    let mut pair: Option<(u32, u32)> = None;
    if has_cap(caps, "MOVE") {
        if let Ok(p) = client.uid_move(&[uid], dst_remote) {
            moved = true;
            pair = p;
        }
    }
    if !moved {
        pair = client.uid_copy(&[uid], dst_remote).map_err(proto_err)?;
        client
            .uid_store(&[uid], StoreMode::Add, Flags::DELETED)
            .map_err(proto_err)?;
        expunge_uids(client, caps, &[uid])?;
    }
    if pair.is_none() {
        pair = find_dst_uid(
            client, dst_remote, src_remote, store, dst_local, key, uidmap,
        );
    }
    Ok(pair)
}

/// Execute journaled folder CREATE/DELETE ops against the server.
/// `remote_list` is the folder list as last fetched; resolution of
/// local names follows [`resolve_remote_folder`] without creating.
/// Completed entries are dropped from the journal; retained ones
/// (e.g. server refused) retry next sync. Returns executed count.
pub fn execute_folder_ops(
    store: &Store,
    client: &mut ImapClient,
    remote_list: &[String],
    uidmap: &mut UidMap,
    state: &mut CondstoreState,
) -> usize {
    execute_folder_ops_in(store, client, remote_list, uidmap, state, "")
}

/// Account-aware variant of [`execute_folder_ops`].
pub fn execute_folder_ops_in(
    store: &Store,
    client: &mut ImapClient,
    remote_list: &[String],
    uidmap: &mut UidMap,
    state: &mut CondstoreState,
    account_prefix: &str,
) -> usize {
    let mut done: Vec<u64> = Vec::new();
    for entry in store.journal_ops() {
        match &entry.op {
            OutboundOp::FolderCreate { name } => {
                if resolve_remote_folder_in(name, account_prefix, remote_list, None).is_some() {
                    done.push(entry.seq);
                } else {
                    let stripped = if account_prefix.is_empty() {
                        name.as_str()
                    } else {
                        strip_account_prefix(name, account_prefix)
                    };
                    let candidate = if stripped.eq_ignore_ascii_case(FOLDER_INBOX) {
                        "INBOX".to_string()
                    } else {
                        stripped.to_string()
                    };
                    if client.create_folder(&candidate).is_ok() {
                        done.push(entry.seq);
                    }
                }
            }
            OutboundOp::FolderDelete { name } => {
                match resolve_remote_folder_in(name, account_prefix, remote_list, None) {
                    None => done.push(entry.seq),
                    Some(remote) => {
                        if client.delete_folder(&remote).is_ok() {
                            let prefix = format!("{}#", remote);
                            uidmap.entries.retain(|k, _| !k.starts_with(&prefix));
                            state.folders.remove(&remote);
                            done.push(entry.seq);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let n = done.len();
    store.drop_journal_seqs(&done);
    n
}

/// Execute journaled message Move/Delete ops whose message is
/// tracked under `src_remote` (which must be SELECTed read-write).
/// `remote_list` resolves destination folders; `local_locations`
/// maps maildir key → (current local folder, flags) and is updated
/// as moves execute. Completed entries are dropped from the
/// journal; failed ones stay for the next sync. Returns executed
/// count.
#[allow(clippy::too_many_arguments)]
pub fn execute_message_ops(
    store: &Store,
    client: &mut ImapClient,
    caps: &[String],
    remote_list: &[String],
    src_remote: &str,
    uidmap: &mut UidMap,
    state: &mut CondstoreState,
    local_locations: &mut HashMap<String, (String, Flags)>,
) -> usize {
    execute_message_ops_in(
        store,
        client,
        caps,
        remote_list,
        src_remote,
        uidmap,
        state,
        local_locations,
        "",
    )
}

/// Account-aware variant of [`execute_message_ops`].
#[allow(clippy::too_many_arguments)]
pub fn execute_message_ops_in(
    store: &Store,
    client: &mut ImapClient,
    caps: &[String],
    remote_list: &[String],
    src_remote: &str,
    uidmap: &mut UidMap,
    state: &mut CondstoreState,
    local_locations: &mut HashMap<String, (String, Flags)>,
    account_prefix: &str,
) -> usize {
    let mut done: Vec<u64> = Vec::new();
    for entry in store.journal_ops() {
        let key = match &entry.op {
            OutboundOp::Move { key, .. } | OutboundOp::Delete { key } => key.clone(),
            _ => continue,
        };
        let Some((remote, uv, uid)) = reverse_lookup(uidmap, &key) else {
            continue;
        };
        if remote != src_remote {
            continue;
        }
        let src_entry = format!("{}#{}#{}", remote, uv, uid);
        match &entry.op {
            OutboundOp::Move { .. } => {
                let Some((dst_local, local_flags)) = local_locations.get(&key).cloned() else {
                    // File gone locally: a later Delete entry (or a
                    // silent removal) supersedes this move.
                    done.push(entry.seq);
                    continue;
                };
                let Some(dst_remote) =
                    resolve_remote_folder_in(&dst_local, account_prefix, remote_list, Some(client))
                else {
                    continue;
                };
                if dst_remote.eq_ignore_ascii_case(src_remote) {
                    done.push(entry.seq);
                    continue;
                }
                match server_move(
                    client,
                    caps,
                    uid,
                    src_remote,
                    &dst_remote,
                    store,
                    &dst_local,
                    &key,
                    uidmap,
                ) {
                    Ok(pair) => {
                        uidmap.entries.remove(&src_entry);
                        state.forget(src_remote, uid);
                        if let Some((duv, duid)) = pair {
                            uidmap
                                .entries
                                .insert(format!("{}#{}#{}", dst_remote, duv, duid), key.clone());
                            state.record_flags(&dst_remote, duv, duid, local_flags);
                        }
                        local_locations.insert(key, (dst_local, local_flags));
                        done.push(entry.seq);
                    }
                    Err(_) => continue,
                }
            }
            OutboundOp::Delete { .. } => {
                let res = client
                    .uid_store(&[uid], StoreMode::Add, Flags::DELETED)
                    .map_err(proto_err)
                    .and_then(|()| expunge_uids(client, caps, &[uid]));
                if res.is_ok() {
                    uidmap.entries.remove(&src_entry);
                    state.forget(src_remote, uid);
                    local_locations.remove(&key);
                    done.push(entry.seq);
                }
            }
            _ => {}
        }
    }
    let n = done.len();
    store.drop_journal_seqs(&done);
    n
}

/// Drop Move/Delete entries whose key is neither present locally
/// nor tracked by any account's UID map (e.g. POP3/local-only
/// messages, or ops superseded before any IMAP sync ran).
/// Folder ops are always kept. `known_keys` is that union.
pub fn prune_journal(store: &Store, known_keys: &HashSet<String>) {
    let seqs: Vec<u64> = store
        .journal_ops()
        .iter()
        .filter(|e| match &e.op {
            OutboundOp::Move { key, .. } | OutboundOp::Delete { key } => !known_keys.contains(key),
            _ => false,
        })
        .map(|e| e.seq)
        .collect();
    store.drop_journal_seqs(&seqs);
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
                        let mut synced_flags = prev.flags.clone();
                        let mut synced_kw = prev.keywords.clone();
                        for uid in &delta.vanished {
                            modseqs.remove(uid);
                            synced_flags.remove(uid);
                            synced_kw.remove(uid);
                            if let Some(key) = uidmap.entries.remove(&format!("{}{}", prefix, uid))
                            {
                                let _ = store.expunge_message_local(local, &key);
                                vanished += 1;
                            }
                        }
                        for fm in &delta.changed {
                            if let (Some(uid), Some(ms)) = (fm.uid, fm.modseq) {
                                modseqs.insert(uid, ms);
                                synced_flags.insert(uid, syncable_flags(fm.flags).0);
                                if let Some(key) =
                                    uidmap.entries.get(&format!("{}{}", prefix, uid)).cloned()
                                {
                                    let _ = store.set_flags(local, &key, fm.flags);
                                    let kw = pull_keywords(
                                        store,
                                        &key,
                                        synced_kw.get(&uid),
                                        &fm.keywords,
                                    );
                                    synced_kw.insert(uid, kw);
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
                                flags: synced_flags,
                                keywords: synced_kw,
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
    let mut synced_flags: HashMap<u32, u32> = if same_validity {
        prev.as_ref().unwrap().flags.clone()
    } else {
        HashMap::new()
    };
    let mut synced_kw: HashMap<u32, Vec<String>> = if same_validity {
        prev.as_ref().unwrap().keywords.clone()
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
        let fetched = client
            .fetch_uids(chunk, "(UID FLAGS MODSEQ)")
            .map_err(proto_err)?;
        for fm in fetched {
            let (Some(uid), Some(ms)) = (fm.uid, fm.modseq) else {
                continue;
            };
            if modseqs.get(&uid) != Some(&ms) {
                synced_flags.insert(uid, syncable_flags(fm.flags).0);
                if let Some(key) = uidmap.entries.get(&format!("{}{}", prefix, uid)).cloned() {
                    let _ = store.set_flags(local, &key, fm.flags);
                    let kw = pull_keywords(store, &key, synced_kw.get(&uid), &fm.keywords);
                    synced_kw.insert(uid, kw);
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
            synced_flags.remove(&uid);
            synced_kw.remove(&uid);
            if let Some(key) = uidmap.entries.remove(&format!("{}{}", prefix, uid)) {
                let _ = store.expunge_message_local(local, &key);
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
            flags: synced_flags,
            keywords: synced_kw,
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
                flags: [(101, Flags::SEEN.0), (102, 0)].into_iter().collect(),
                keywords: [(101, vec!["$label1".to_string()])].into_iter().collect(),
            },
        );
        s.save(&path).unwrap();
        let loaded = CondstoreState::load(&path);
        assert_eq!(loaded.folders["INBOX"].highest_modseq, 99);
        assert_eq!(loaded.folders["INBOX"].modseqs[&101], 700);
        assert_eq!(loaded.folders["INBOX"].flags[&101], Flags::SEEN.0);
        assert_eq!(loaded.folders["INBOX"].flags[&102], 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_flags_resets_on_uidvalidity_change() {
        let mut s = CondstoreState::default();
        s.record_flags("INBOX", 1, 10, Flags::SEEN | Flags::DELETED);
        // Only syncable bits are baselined.
        assert_eq!(s.folders["INBOX"].flags[&10], Flags::SEEN.0);
        s.record_flags("INBOX", 2, 11, Flags::FLAGGED);
        let f = &s.folders["INBOX"];
        assert_eq!(f.uidvalidity, 2);
        assert_eq!(f.flags.len(), 1);
        assert_eq!(f.flags[&11], Flags::FLAGGED.0);
    }

    /// Mock server for push tests: UID FETCH (UID FLAGS) answers
    /// `FLAGS ()`, UID STORE lines are captured into `stored`.
    fn push_mock() -> (
        u16,
        std::thread::JoinHandle<()>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        push_mock_with("* 1 FETCH (UID 101 FLAGS ())")
    }

    /// Like [`push_mock`], answering FETCH with `fetch_line`.
    fn push_mock_with(
        fetch_line: &'static str,
    ) -> (
        u16,
        std::thread::JoinHandle<()>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        let stored = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stored_srv = stored.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut r = BufReader::new(stream);
            w.write_all(b"* OK mock ready\r\n").unwrap();
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let line = line.trim_end().to_string();
                let tag = line.split_whitespace().next().unwrap_or("a1").to_string();
                if line.contains(" FETCH ") {
                    w.write_all(format!("{fetch_line}\r\n").as_bytes()).unwrap();
                    w.write_all(format!("{tag} OK FETCH done\r\n").as_bytes())
                        .unwrap();
                } else if line.contains(" STORE ") {
                    stored_srv.lock().unwrap().push(line.clone());
                    w.write_all(format!("{tag} OK STORE done\r\n").as_bytes())
                        .unwrap();
                } else if line.contains("LOGOUT") {
                    w.write_all(format!("{tag} OK\r\n").as_bytes()).unwrap();
                    break;
                } else {
                    w.write_all(format!("{tag} OK\r\n").as_bytes()).unwrap();
                }
                w.flush().unwrap();
            }
        });
        (port, handle, stored)
    }

    /// Mock server for journal-execution tests: captures command
    /// lines and answers COPY/MOVE with COPYUID pairs.
    fn exec_mock() -> (
        u16,
        std::thread::JoinHandle<()>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let srv_lines = lines.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut r = BufReader::new(stream);
            w.write_all(b"* OK mock ready\r\n").unwrap();
            loop {
                let mut l = String::new();
                if r.read_line(&mut l).unwrap() == 0 {
                    break;
                }
                let l = l.trim_end().to_string();
                let tag = l.split_whitespace().next().unwrap_or("a1").to_string();
                srv_lines.lock().unwrap().push(l.clone());
                if l.contains("LOGOUT") {
                    w.write_all(format!("{tag} OK\r\n").as_bytes()).unwrap();
                    break;
                } else if l.contains("SELECT") {
                    w.write_all(b"* OK [UIDVALIDITY 4242] UIDs\r\n").unwrap();
                    w.write_all(format!("{tag} OK [READ-WRITE] done\r\n").as_bytes())
                        .unwrap();
                } else if l.contains("UID COPY") {
                    w.write_all(format!("{tag} OK [COPYUID 4242 7 55] COPY done\r\n").as_bytes())
                        .unwrap();
                } else if l.contains("UID MOVE") {
                    w.write_all(format!("{tag} OK [COPYUID 4242 7 56] MOVE done\r\n").as_bytes())
                        .unwrap();
                } else {
                    w.write_all(format!("{tag} OK done\r\n").as_bytes())
                        .unwrap();
                }
                w.flush().unwrap();
            }
        });
        (port, handle, lines)
    }

    fn exec_store(tag: &str) -> (Store, std::path::PathBuf, String) {
        let root = std::env::temp_dir().join(format!("rustbird-exec-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root);
        store.init().unwrap();
        let raw =
            b"From: a@example.com\r\nMessage-ID: <m1@example.com>\r\nSubject: hi\r\n\r\nbody\r\n";
        let key = store.add_message("Inbox", raw, Flags::default()).unwrap();
        (store, root, key)
    }

    fn connect(port: u16) -> ImapClient {
        ImapClient::new(Box::new(
            std::net::TcpStream::connect(("127.0.0.1", port)).unwrap(),
        ))
        .unwrap()
    }

    #[test]
    fn execute_move_copy_fallback_and_move_cap() {
        for (caps, expect_move, dst_uid) in [
            (vec!["UIDPLUS".to_string()], false, 55),
            (vec!["UIDPLUS".to_string(), "MOVE".to_string()], true, 56),
        ] {
            let (store, root, key) = exec_store(if expect_move { "move" } else { "copy" });
            store.create_folder("Archive").unwrap();
            store.move_message("Inbox", &key, "Archive").unwrap();
            assert_eq!(store.journal_ops().len(), 1);
            let mut uidmap = UidMap::default();
            uidmap.entries.insert("INBOX#4242#101".into(), key.clone());
            let mut state = CondstoreState::default();
            let mut locations: HashMap<String, (String, Flags)> =
                [(key.clone(), ("Archive".to_string(), Flags::default()))]
                    .into_iter()
                    .collect();
            let (port, server, lines) = exec_mock();
            let mut client = connect(port);
            client.select("INBOX").unwrap();
            let remote = vec!["INBOX".to_string(), "Archive".to_string()];
            let n = execute_message_ops(
                &store,
                &mut client,
                &caps,
                &remote,
                "INBOX",
                &mut uidmap,
                &mut state,
                &mut locations,
            );
            assert_eq!(n, 1);
            assert!(store.journal_ops().is_empty());
            assert_eq!(
                uidmap.entries.get(&format!("Archive#4242#{}", dst_uid)),
                Some(&key)
            );
            assert!(!uidmap.entries.contains_key("INBOX#4242#101"));
            assert_eq!(state.folders["Archive"].flags[&dst_uid], 0);
            {
                let lines = lines.lock().unwrap();
                if expect_move {
                    assert!(
                        lines.iter().any(|l| l.contains("UID MOVE 101")),
                        "{lines:?}"
                    );
                    assert!(!lines.iter().any(|l| l.contains("UID COPY")), "{lines:?}");
                } else {
                    assert!(
                        lines.iter().any(|l| l.contains("UID COPY 101")),
                        "{lines:?}"
                    );
                    assert!(
                        lines
                            .iter()
                            .any(|l| l.contains("+FLAGS.SILENT (\\Deleted)")),
                        "{lines:?}"
                    );
                    assert!(
                        lines.iter().any(|l| l.contains("UID EXPUNGE 101")),
                        "{lines:?}"
                    );
                }
            }
            client.logout().unwrap();
            server.join().unwrap();
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn execute_delete_and_folder_ops() {
        let (store, root, key) = exec_store("del");
        store.expunge_message("Inbox", &key).unwrap();
        assert_eq!(store.journal_ops().len(), 1);
        let mut uidmap = UidMap::default();
        uidmap.entries.insert("INBOX#4242#101".into(), key.clone());
        uidmap
            .entries
            .insert("Old#4242#301".into(), "old-key".into());
        let mut state = CondstoreState::default();
        let mut locations: HashMap<String, (String, Flags)> = HashMap::new();
        store.record_folder_create("Projects/2026");
        store.create_folder("Old").unwrap();
        store.delete_folder("Old").unwrap();
        let (port, server, lines) = exec_mock();
        let mut client = connect(port);
        client.select("INBOX").unwrap();
        let remote = vec!["INBOX".to_string(), "Old".to_string()];
        let caps = vec!["UIDPLUS".to_string()];
        let n = execute_message_ops(
            &store,
            &mut client,
            &caps,
            &remote,
            "INBOX",
            &mut uidmap,
            &mut state,
            &mut locations,
        );
        assert_eq!(n, 1);
        assert!(!uidmap.entries.contains_key("INBOX#4242#101"));
        let n = execute_folder_ops(&store, &mut client, &remote, &mut uidmap, &mut state);
        assert_eq!(n, 2);
        assert!(!uidmap.entries.contains_key("Old#4242#301"));
        assert!(store.journal_ops().is_empty(), "{:?}", store.journal_ops());
        {
            let lines = lines.lock().unwrap();
            assert!(
                lines
                    .iter()
                    .any(|l| l.contains("+FLAGS.SILENT (\\Deleted)")),
                "{lines:?}"
            );
            assert!(
                lines.iter().any(|l| l.contains("UID EXPUNGE 101")),
                "{lines:?}"
            );
            assert!(
                lines.iter().any(|l| l.contains("CREATE \"Projects/2026\"")),
                "{lines:?}"
            );
            assert!(
                lines.iter().any(|l| l.contains("DELETE \"Old\"")),
                "{lines:?}"
            );
        }
        client.logout().unwrap();
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_server_keywords_is_three_way() {
        let v = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // Server added `work`, dropped `old`; local-only `mine` stays.
        assert_eq!(
            merge_server_keywords(&v(&["mine", "old"]), &v(&["old"]), &v(&["work"])),
            v(&["mine", "work"])
        );
        // No baseline: union, nothing removed.
        assert_eq!(
            merge_server_keywords(&v(&["mine"]), &[], &v(&["$label1"])),
            v(&["$label1", "mine"])
        );
        // Server unchanged since baseline: a local-only tag survives
        // (e.g. a server that refused the keyword).
        assert_eq!(
            merge_server_keywords(&v(&["mine"]), &v(&[]), &v(&[])),
            v(&["mine"])
        );
    }

    #[test]
    fn push_keywords_bootstraps_then_diffs() {
        use std::net::TcpStream;
        let root =
            std::env::temp_dir().join(format!("rustbird-kwpush-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root);
        store.init().unwrap();
        let raw = b"From: a@example.com\r\nSubject: hi\r\n\r\nbody\r\n";
        let key = store.add_message("Inbox", raw, Flags::SEEN).unwrap();
        let mut uidmap = UidMap::default();
        uidmap
            .entries
            .insert("INBOX#4242#101".to_string(), key.clone());
        // Tagged locally before this sync knew the server's keywords.
        store.set_tags(&key, &["todo"]).unwrap();

        let (port, server, stored) =
            push_mock_with("* 1 FETCH (UID 101 FLAGS (\\Seen $label1 $Forwarded))");
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut client = ImapClient::new(Box::new(stream)).unwrap();
        let mut state = CondstoreState::default();
        let mut info = rustbird_proto::SelectInfo {
            uidvalidity: Some(4242),
            ..Default::default()
        };
        let push = |client: &mut ImapClient,
                    state: &mut CondstoreState,
                    info: &rustbird_proto::SelectInfo| {
            push_folder_keywords(
                &store,
                client,
                "INBOX",
                "Inbox",
                &uidmap,
                state,
                info,
                &[101],
            )
            .unwrap()
        };
        // Bootstrap: server $label1 merges in ($Forwarded is not a
        // tag), local `todo` is pushed, nothing is removed.
        assert_eq!(push(&mut client, &mut state, &info), 1);
        assert_eq!(store.tags_of(&key), vec!["$label1", "todo"]);
        assert_eq!(
            state.folders["INBOX"].keywords[&101],
            vec!["$label1", "todo"]
        );
        {
            let lines = stored.lock().unwrap();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(
                lines[0].contains("UID STORE 101 +FLAGS.SILENT (todo)"),
                "{}",
                lines[0]
            );
        }
        // Unchanged: no STORE.
        assert_eq!(push(&mut client, &mut state, &info), 0);
        // Local removal reaches the server.
        store.remove_tag(&key, "$label1").unwrap();
        assert_eq!(push(&mut client, &mut state, &info), 1);
        assert!(stored.lock().unwrap()[1].contains("UID STORE 101 -FLAGS.SILENT ($label1)"));
        // A server without `\*` in PERMANENTFLAGS never gets new
        // keywords: the tag stays local-only and unbaselined.
        info.permanent_flags = Some(vec!["\\Seen".into(), "$label1".into()]);
        store.add_tags(&key, &["project"]).unwrap();
        assert_eq!(push(&mut client, &mut state, &info), 0);
        assert_eq!(stored.lock().unwrap().len(), 2);
        assert_eq!(state.folders["INBOX"].keywords[&101], vec!["todo"]);
        assert_eq!(store.tags_of(&key), vec!["project", "todo"]);
        client.logout().unwrap();
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn push_read_in_rustbird_reaches_server() {
        use std::net::TcpStream;
        let root = std::env::temp_dir().join(format!("rustbird-push-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root);
        store.init().unwrap();
        let raw = b"From: a@example.com\r\nSubject: hi\r\n\r\nbody\r\n";
        let key = store.add_message("Inbox", raw, Flags::default()).unwrap();
        let mut uidmap = UidMap::default();
        uidmap
            .entries
            .insert("INBOX#4242#101".to_string(), key.clone());
        // Simulate opening the message in the GUI (local-only toggle).
        store.toggle_flags("Inbox", &key, Flags::SEEN).unwrap();

        let (port, server, stored) = push_mock();
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut client = ImapClient::new(Box::new(stream)).unwrap();
        let mut state = CondstoreState::default();
        let pushed = push_folder_flags(
            &store,
            &mut client,
            "INBOX",
            "Inbox",
            &uidmap,
            &mut state,
            4242,
            &[101],
        )
        .unwrap();
        assert_eq!(pushed, 1);
        assert_eq!(state.folders["INBOX"].flags[&101], Flags::SEEN.0);
        {
            let lines = stored.lock().unwrap();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(
                lines[0].contains("UID STORE 101 +FLAGS.SILENT (\\Seen)"),
                "{}",
                lines[0]
            );
        }
        // No local change since: baseline suppresses a second STORE.
        let pushed = push_folder_flags(
            &store,
            &mut client,
            "INBOX",
            "Inbox",
            &uidmap,
            &mut state,
            4242,
            &[101],
        )
        .unwrap();
        assert_eq!(pushed, 0);
        assert_eq!(stored.lock().unwrap().len(), 1);
        // Marking unread locally removes \Seen on the server.
        store.toggle_flags("Inbox", &key, Flags::SEEN).unwrap();
        let pushed = push_folder_flags(
            &store,
            &mut client,
            "INBOX",
            "Inbox",
            &uidmap,
            &mut state,
            4242,
            &[101],
        )
        .unwrap();
        assert_eq!(pushed, 1);
        assert_eq!(state.folders["INBOX"].flags[&101], 0);
        {
            let lines = stored.lock().unwrap();
            assert_eq!(lines.len(), 2, "{lines:?}");
            assert!(
                lines[1].contains("UID STORE 101 -FLAGS.SILENT (\\Seen)"),
                "{}",
                lines[1]
            );
        }
        client.logout().unwrap();
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
