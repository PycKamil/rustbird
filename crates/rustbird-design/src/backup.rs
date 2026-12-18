// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use rustbird_core::*;

pub use rustbird_app::backup::{
    backup_needs_key, backup_open_bytes, backup_seal_opaque, collect_profile_files,
    random_filename, restore_profile_files, write_profile_env, BACKUP_FILES,
};

// ------------------------------------------------------------------ account form helpers

pub fn endpoint(hostport: &str, default_port: u16) -> (String, u16) {
    let s = hostport.trim();
    match s.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            (h.trim().to_string(), p.parse().unwrap_or(default_port))
        }
        _ => (s.to_string(), default_port),
    }
}

pub fn server_from(
    hostport: &str,
    user: &str,
    sec: Security,
    default_port: u16,
    pw_env: &str,
) -> Option<ServerConfig> {
    if hostport.trim().is_empty() {
        return None;
    }
    let (host, port) = endpoint(hostport, default_port);
    Some(ServerConfig {
        host,
        port,
        security: sec,
        username: user.trim().to_string(),
        password_env: if pw_env.trim().is_empty() {
            None
        } else {
            Some(pw_env.trim().to_string())
        },
        password_keychain: None,
        oauth: None,
    })
}

pub fn sig_from_form(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.replace("\\n", "\n"))
    }
}

pub fn hostport(s: &Option<ServerConfig>) -> String {
    s.as_ref()
        .map(|c| format!("{}:{}", c.host, c.port))
        .unwrap_or_default()
}

pub fn user(s: &Option<ServerConfig>) -> String {
    s.as_ref().map(|c| c.username.clone()).unwrap_or_default()
}

pub fn sec(s: &Option<ServerConfig>, default: Security) -> Security {
    s.as_ref().map(|c| c.security).unwrap_or(default)
}
