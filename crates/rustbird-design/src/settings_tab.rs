// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Settings tab: full main pane with appearance, general, junk, accounts,
//! profile import/export and encrypted backup.

use super::backup::*;
use super::*;

struct AccountDragPreview {
    name: String,
    email: String,
}

impl Render for AccountDragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(10.0))
            .py(px(7.0))
            .min_w(px(276.0))
            .rounded_md()
            .bg(p.surface)
            .border_1()
            .border_color(p.accent)
            .shadow_2xl()
            .occlude()
            .child(Avatar::new().name(self.name.clone()).with_size(px(30.0)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.fg)
                            .child(self.name.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(p.muted)
                            .child(self.email.clone()),
                    ),
            )
            .child(
                Icon::new(KitIcon::GripVertical)
                    .size(px(11.0))
                    .text_color(p.muted),
            )
    }
}

/// OAuth provider implied by the form's servers: Microsoft-hosted
/// (office365 / outlook.com) -> Microsoft, anything else -> Google.
fn form_oauth_provider(f: &AccountForm) -> OAuthProvider {
    let host = [&f.imap_host, &f.smtp_host]
        .into_iter()
        .map(|h| h.trim())
        .find(|h| !h.is_empty())
        .unwrap_or("");
    OAuthProvider::for_host(host.rsplit_once(':').map_or(host, |(h, _)| h))
}

impl DesignApp {
    pub fn new_account_form(&mut self) {
        self.account_form = AccountForm::default();
        self.account_edit_id = None;
    }

    pub fn edit_account(&mut self, id: &str) {
        let Some(a) = self.profile.accounts.iter().find(|a| a.id == id).cloned() else {
            return;
        };
        let pw_env = [&a.imap, &a.smtp]
            .into_iter()
            .flatten()
            .find_map(|s| s.password_env.clone())
            .unwrap_or_default();
        let oauth = [a.imap.as_ref(), a.smtp.as_ref()]
            .into_iter()
            .flatten()
            .find_map(|s| s.oauth.clone());
        self.account_form = AccountForm {
            email: a.email.clone(),
            name: a.name.clone(),
            imap_host: hostport(&a.imap),
            imap_user: user(&a.imap),
            imap_sec: sec(&a.imap, Security::Tls),
            smtp_host: hostport(&a.smtp),
            smtp_user: user(&a.smtp),
            smtp_sec: sec(&a.smtp, Security::Tls),
            password_env: pw_env,
            password: String::new(),
            oauth_client_id: oauth
                .as_ref()
                .map(|o| o.client_id.clone())
                .unwrap_or_default(),
            oauth_secret_env: oauth
                .as_ref()
                .map(|o| o.client_secret_env.clone())
                .unwrap_or_default(),
            exclude_folders: a.sync_exclude_folders.join(", "),
            signature: a.signature.clone().unwrap_or_default().replace('\n', "\\n"),
            error: String::new(),
        };
        self.account_edit_id = Some(a.id.clone());
    }

    pub fn move_account(&mut self, id: &str, delta: i32) {
        let Some(pos) = self.profile.accounts.iter().position(|a| a.id == id) else {
            return;
        };
        let target = pos as i32 + delta;
        if target < 0 || target as usize >= self.profile.accounts.len() {
            return;
        }
        self.profile.accounts.swap(pos, target as usize);
        match self.profile.save(&self.profile_dir) {
            Ok(()) => self.set_status("Account order saved"),
            Err(e) => self.set_status(format!("Could not save account order: {}", e)),
        }
    }

    pub fn reorder_account_dragged(&mut self, dragged_id: &str, target_idx: usize) {
        let Some(from) = self
            .profile
            .accounts
            .iter()
            .position(|a| a.id == dragged_id)
        else {
            return;
        };
        if target_idx >= self.profile.accounts.len() || from == target_idx {
            return;
        }
        let acc = self.profile.accounts.remove(from);
        self.profile.accounts.insert(target_idx, acc);
        match self.profile.save(&self.profile_dir) {
            Ok(()) => self.set_status("Account order saved"),
            Err(e) => self.set_status(format!("Could not save account order: {}", e)),
        }
    }

    fn storage_option(
        &self,
        id: &'static str,
        title: &str,
        desc: &str,
        selected: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut DesignApp, &mut Context<DesignApp>) + 'static,
    ) -> gpui::AnyElement {
        let p = palette(cx);
        div()
            .id(id)
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(6.0))
            .py(px(6.0))
            .rounded_md()
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .on_click(cx.listener(move |app, _ev, _w, cx| {
                f(app, cx);
                cx.notify();
            }))
            .child(
                div()
                    .w(px(15.0))
                    .h(px(15.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(if selected { p.accent } else { p.border })
                    .when(selected, |d| d.bg(p.accent))
                    .when(selected, |d| {
                        d.child(
                            Icon::new(KitIcon::Check)
                                .size(px(10.0))
                                .text_color(p.accent_fg),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .min_w_0()
                    .flex_1()
                    .child(div().text_sm().text_color(p.fg).child(title.to_string()))
                    .when(!desc.is_empty(), |d| {
                        d.child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::NORMAL)
                                .text_color(p.muted)
                                .line_height(px(16.0))
                                .child(desc.to_string()),
                        )
                    }),
            )
            .into_any_element()
    }
    pub fn add_account_from_form(&mut self) {
        let f = self.account_form.clone();
        let email = f.email.trim().to_string();
        if !email.contains('@') {
            self.account_form.error = "Enter a valid email address.".into();
            return;
        }
        let mut imap = server_from(
            &f.imap_host,
            &f.imap_user,
            f.imap_sec,
            if f.imap_sec == Security::Tls {
                993
            } else {
                143
            },
            &f.password_env,
        );
        let mut smtp = server_from(
            &f.smtp_host,
            &f.smtp_user,
            f.smtp_sec,
            if f.smtp_sec == Security::Tls {
                465
            } else {
                587
            },
            &f.password_env,
        );
        if imap.is_none() && smtp.is_none() {
            self.account_form.error = "Enter at least one server (IMAP or SMTP).".into();
            return;
        }
        if !f.oauth_client_id.trim().is_empty() {
            let provider = form_oauth_provider(&f);
            if f.oauth_secret_env.trim().is_empty() && provider == OAuthProvider::Google {
                self.account_form.error = "OAuth client ID needs the secret env var name.".into();
                return;
            }
            let oauth = OAuthConfig {
                provider,
                client_id: f.oauth_client_id.trim().to_string(),
                client_secret_env: f.oauth_secret_env.trim().to_string(),
            };
            for c in [&mut imap, &mut smtp].into_iter().flatten() {
                c.oauth = Some(oauth.clone());
            }
        }
        let exclude_folders: Vec<String> = f
            .exclude_folders
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let id = match &self.account_edit_id {
            Some(existing) => existing.clone(),
            None => email.split('@').next().unwrap_or("account").to_string(),
        };
        let mut acc = Account {
            id: id.clone(),
            name: if f.name.trim().is_empty() {
                email.clone()
            } else {
                f.name.trim().to_string()
            },
            email,
            imap,
            pop3: None,
            smtp,
            signature: sig_from_form(&f.signature),
            sync_exclude_folders: exclude_folders,
            folder_prefix: None,
        };
        let password = f.password.trim().to_string();
        let mut password_env_name = f.password_env.trim().to_string();
        if !password.is_empty() {
            if password_env_name.is_empty() {
                password_env_name = rustbird_app::accounts::derived_password_env(&acc);
            }
            for c in [&mut acc.imap, &mut acc.smtp, &mut acc.pop3]
                .into_iter()
                .flatten()
            {
                c.password_env = Some(password_env_name.clone());
            }
        }
        let id = self.profile.upsert_account(acc);
        match self.profile.save(&self.profile_dir) {
            Ok(()) => {
                self.account_form.error.clear();
                self.account_edit_id = Some(id.clone());
                if !password.is_empty() && !password_env_name.is_empty() {
                    std::env::set_var(&password_env_name, &password);
                    match write_profile_env(
                        &self.profile_dir,
                        &[(password_env_name.clone(), password)],
                    ) {
                        Ok(()) => self.set_status(format!(
                            "Account {} saved; app password stored in encrypted .env as {}",
                            id, password_env_name
                        )),
                        Err(e) => self
                            .set_status(format!("Account saved, but writing .env failed: {}", e)),
                    }
                    self.account_form.password.clear();
                    if let Some(input) = self.inputs.get(&FieldId::AcctPassword) {
                        // The input is resynced from the form by render/sync_inputs.
                        let _ = input;
                    }
                } else {
                    self.set_status(format!("Account {} saved", id));
                }
                self.refresh_folders();
            }
            Err(e) => self.account_form.error = format!("Save failed: {}", e),
        }
    }

    /// Test an account's incoming login off the UI thread; shows the exact
    /// server response/error in the form and beside the account row.
    pub fn test_account_login(&mut self, id: &str, cx: &mut Context<Self>) {
        load_profile_env(&self.profile_dir);
        let Some(acc) = self.profile.accounts.iter().find(|a| a.id == id).cloned() else {
            self.account_form.error = "Save the account before testing login.".into();
            return;
        };
        let dir = self.profile_dir.clone();
        let aid = acc.id.clone();
        run_async_dialog(
            cx,
            move || rustbird_app::accounts::test_login(&dir, &acc),
            move |app, result, cx| {
                match result {
                    Ok(msg) => {
                        app.account_form.error.clear();
                        app.sync_errors.remove(&aid);
                        app.last_account_test.insert(aid.clone(), msg.clone());
                        app.set_status(format!("{}: {}", aid, msg));
                    }
                    Err(e) => {
                        app.account_form.error = e.clone();
                        app.last_account_test.insert(aid.clone(), e.clone());
                        app.set_status(format!("{} login failed: {}", aid, e));
                    }
                }
                cx.notify();
            },
        );
    }

    pub fn start_oauth_signin(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let f = self.account_form.clone();
        let provider = form_oauth_provider(&f);
        let oauth = match rustbird_app::accounts::resolve_oauth_config(
            &self.profile_dir,
            provider,
            Some(f.oauth_client_id.clone()),
            Some(f.oauth_secret_env.clone()),
        ) {
            Ok(o) => o,
            Err(e) => {
                self.account_form.error = e.to_string();
                return;
            }
        };
        let client_id = oauth.client_id.clone();
        let hint = f.email.trim().to_string();
        let email = hint.clone();
        let user_or_email = |u: &str| {
            if u.trim().is_empty() {
                email.clone()
            } else {
                u.trim().to_string()
            }
        };
        let mk = |host: &str, u: &str, sec: Security, def: u16| -> Option<ServerConfig> {
            server_from(host, u, sec, def, "").map(|mut c| {
                c.oauth = Some(oauth.clone());
                c
            })
        };
        let mut cfgs: Vec<ServerConfig> = Vec::new();
        if let Some(c) = mk(&f.imap_host, &user_or_email(&f.imap_user), f.imap_sec, 993) {
            cfgs.push(c);
        }
        if let Some(c) = mk(&f.smtp_host, &user_or_email(&f.smtp_user), f.smtp_sec, 465) {
            cfgs.push(c);
        }
        if cfgs.is_empty() {
            self.account_form.error =
                "Enter at least one server host above before signing in.".into();
            return;
        }
        let secret = match rustbird_proto::oauth::resolve_client_secret(&cfgs[0], &self.profile_dir)
        {
            Ok(s) => s,
            Err(e) => {
                self.account_form.error = e.to_string();
                return;
            }
        };
        let profile_dir = self.profile_dir.clone();
        let edit_id = self.account_edit_id.clone();
        let oauth_for_save = oauth.clone();
        let (tx, rx) = channel::<PendingResult>();
        thread::spawn(move || {
            let name = provider.label();
            let result = rustbird_proto::oauth::run_loopback_oauth(
                provider,
                &client_id,
                secret.as_deref(),
                Some(&hint),
                |_url| {},
            );
            let mut sync_account: Option<String> = None;
            let text = match result {
                Ok(outcome) => {
                    match rustbird_app::accounts::store_tokens(&profile_dir, &cfgs, &outcome) {
                        Ok(done) => {
                            let mut profile = Profile::load(&profile_dir);
                            let mut updated = false;
                            for a in &mut profile.accounts {
                                let matches_id = edit_id.as_deref() == Some(a.id.as_str());
                                let matches_email =
                                    !email.is_empty() && a.email.eq_ignore_ascii_case(&email);
                                if matches_id || matches_email {
                                    for c in [&mut a.imap, &mut a.pop3, &mut a.smtp]
                                        .into_iter()
                                        .flatten()
                                    {
                                        c.oauth = Some(oauth_for_save.clone());
                                    }
                                    sync_account = Some(a.id.clone());
                                    updated = true;
                                }
                            }
                            if updated {
                                let _ = profile.save(&profile_dir);
                            }
                            format!("OK: {} sign-in complete ({})", name, done.join(", "))
                        }
                        Err(e) => format!(
                            "ERR: {} sign-in succeeded but saving tokens failed: {}",
                            name, e
                        ),
                    }
                }
                Err(e) => format!("ERR: {} sign-in failed: {}", name, e),
            };
            let _ = tx.send(PendingResult {
                text,
                new_mail: Vec::new(),
                notify: false,
                sync_account,
                sync_errors: Vec::new(),
                attempted_accounts: Vec::new(),
                details: Vec::new(),
            });
        });
        self.pending = Some(rx);
        self.pending_label = format!("{} sign-in.", provider.label());
        self.set_status("Waiting for browser sign-in (complete it in your browser).");
        self.start_poll(cx);
    }

    pub fn start_oauth_oneclick(&mut self, provider: OAuthProvider, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let f = self.account_form.clone();
        let use_fields = form_oauth_provider(&f) == provider;
        let field = |v: &str| use_fields.then(|| v.to_string());
        let setup = rustbird_app::accounts::OAuthSetup {
            provider,
            client_id: field(&f.oauth_client_id),
            client_secret_env: field(&f.oauth_secret_env),
            email_fallback: Some(f.email.clone()),
            name: Some(f.name.clone()),
            include_all_mail: false,
        };
        let kind = match provider {
            OAuthProvider::Google => "Gmail",
            OAuthProvider::Microsoft => "Microsoft",
        };
        let signin = match rustbird_app::accounts::prepare_oauth_account(&self.profile_dir, setup) {
            Ok(s) => s,
            Err(e) => {
                self.account_form.error = e.to_string();
                return;
            }
        };
        let (tx, rx) = channel::<PendingResult>();
        thread::spawn(move || {
            let mut sync_account = None;
            let text = match signin.run(|_url| {}) {
                Ok(acc) => {
                    sync_account = Some(acc.id.clone());
                    format!("OK: {} account {} added - syncing now", kind, acc.email)
                }
                Err(e) => format!("ERR: {} sign-in failed: {}", kind, e),
            };
            let _ = tx.send(PendingResult {
                text,
                new_mail: Vec::new(),
                notify: false,
                sync_account,
                sync_errors: Vec::new(),
                attempted_accounts: Vec::new(),
                details: Vec::new(),
            });
        });
        self.pending = Some(rx);
        self.pending_label = format!("{} sign-in.", kind);
        self.set_status("Waiting for browser sign-in (complete it in your browser).");
        self.start_poll(cx);
    }

    pub fn import_mbox(&mut self, cx: &mut Context<Self>) {
        let folder = self
            .selected_account_prefix()
            .map(|p| format!("{}/{}", p, FOLDER_INBOX))
            .unwrap_or_else(|| FOLDER_INBOX.to_string());
        let store = self.store.clone();
        let folder_for_work = folder.clone();
        run_async_dialog(
            cx,
            move || -> Result<Option<usize>, String> {
                let Some(path) = rfd::FileDialog::new()
                    .add_filter("mbox", &["mbox", "txt"])
                    .pick_file()
                else {
                    return Ok(None);
                };
                let bytes = std::fs::read(&path).map_err(|e| format!("Read failed: {}", e))?;
                store
                    .import_mbox(&folder_for_work, &bytes)
                    .map(Some)
                    .map_err(|e| format!("Import failed: {}", e))
            },
            move |app, result, _cx| match result {
                Ok(Some(n)) => {
                    app.set_status(format!("Imported {} messages into {}", n, folder));
                    app.refresh_folders();
                    app.refresh_messages();
                }
                Ok(None) => {}
                Err(e) => app.set_status(e),
            },
        );
    }

    pub fn import_thunderbird(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let profile_dir = self.profile_dir.clone();
        let store = self.store.clone();
        run_async_dialog(
            cx,
            move || -> Result<Option<String>, String> {
                let mut roots = discover_thunderbird_profile_dirs();
                if roots.is_empty() {
                    let Some(dir) = rfd::FileDialog::new()
                        .set_title("Choose a Thunderbird profile folder")
                        .pick_folder()
                    else {
                        return Ok(None);
                    };
                    let looks_profile = |p: &std::path::Path| {
                        p.join("prefs.js").is_file()
                            || p.join("Mail").is_dir()
                            || p.join("ImapMail").is_dir()
                    };
                    fn collect_roots(
                        dir: &std::path::Path,
                        looks_profile: &dyn Fn(&std::path::Path) -> bool,
                        out: &mut Vec<PathBuf>,
                    ) {
                        if looks_profile(dir) {
                            if !out.iter().any(|p| p == dir) {
                                out.push(dir.to_path_buf());
                            }
                            return;
                        }
                        if let Ok(rd) = std::fs::read_dir(dir) {
                            for entry in rd.flatten() {
                                let p = entry.path();
                                if p.is_dir() {
                                    collect_roots(&p, looks_profile, out);
                                }
                            }
                        }
                    }
                    collect_roots(&dir, &looks_profile, &mut roots);
                    if roots.is_empty() {
                        roots.push(dir);
                    }
                }
                let mut profile = Profile::load(&profile_dir);
                let accounts =
                    rustbird_app::thunderbird::migrate_accounts_from_roots(&mut profile, &roots);
                if accounts.accounts_added > 0 || accounts.signatures_filled > 0 {
                    profile.ensure_folder_prefixes();
                    profile
                        .save(&profile_dir)
                        .map_err(|e| format!("Saving imported accounts failed: {}", e))?;
                }
                let mail = store
                    .migrate_thunderbird_from_roots(&roots)
                    .map_err(|e| format!("Thunderbird mail import failed: {}", e))?;
                let sigs =
                    signature::import_thunderbird_signatures_from_roots(&profile_dir, &roots);
                let mut parts: Vec<String> = Vec::new();
                if mail.messages > 0 {
                    parts.push(format!(
                        "{} message(s) in {} folder(s)",
                        mail.messages,
                        mail.folders.len()
                    ));
                }
                if accounts.accounts_added > 0 {
                    parts.push(format!("{} account(s)", accounts.accounts_added));
                }
                if accounts.signatures_filled > 0 {
                    parts.push(format!(
                        "{} account signature(s)",
                        accounts.signatures_filled
                    ));
                }
                if sigs > 0 {
                    parts.push(format!("{} PDF signature(s)", sigs));
                }
                if parts.is_empty() {
                    if accounts.profiles == 0 && mail.profiles == 0 && sigs == 0 {
                        return Ok(Some(
                            "No Thunderbird profile data found in the selected folder(s)."
                                .to_string(),
                        ));
                    }
                    parts.push("nothing new (already imported)".to_string());
                }
                Ok(Some(format!(
                    "Thunderbird import complete: {}",
                    parts.join(", ")
                )))
            },
            |app, result, _cx| match result {
                Ok(Some(msg)) => {
                    app.profile = Profile::load(&app.profile_dir);
                    app.signatures = signature::load_signatures(&app.profile_dir);
                    app.reading_cache = None;
                    app.new_account_form();
                    app.refresh_folders();
                    app.refresh_messages();
                    app.kick_gloda_reconcile();
                    app.set_status(msg);
                }
                Ok(None) => {}
                Err(e) => app.set_status(e),
            },
        );
    }

    pub fn export_folder(&mut self, cx: &mut Context<Self>) {
        let folder = self.selected_folder.clone();
        let store = self.store.clone();
        let folder_for_work = folder.clone();
        run_async_dialog(
            cx,
            move || -> Result<Option<std::path::PathBuf>, String> {
                let Some(path) = rfd::FileDialog::new()
                    .set_file_name(format!("{}.mbox", folder_for_work.to_ascii_lowercase()))
                    .save_file()
                else {
                    return Ok(None);
                };
                let bytes = store
                    .export_mbox(&folder_for_work)
                    .map_err(|e| format!("Export failed: {}", e))?;
                std::fs::write(&path, &bytes).map_err(|e| format!("Export failed: {}", e))?;
                Ok(Some(path))
            },
            move |app, result, _cx| match result {
                Ok(Some(path)) => {
                    app.set_status(format!("Exported {} to {}", folder, path.display()))
                }
                Ok(None) => {}
                Err(e) => app.set_status(e),
            },
        );
    }

    fn backup_payload(&self) -> serde_json::Value {
        let mut files = serde_json::Map::new();
        for name in BACKUP_FILES {
            let path = self.profile_dir.join(name);
            if let Ok(bytes) = rustbird_core::secure::read_profile_bytes(&self.profile_dir, &path) {
                if let Ok(text) = String::from_utf8(bytes) {
                    files.insert((*name).to_string(), serde_json::Value::String(text));
                }
            }
        }
        let mut passwords = serde_json::Map::new();
        for a in &self.profile.accounts {
            for server in [&a.imap, &a.pop3, &a.smtp].into_iter().flatten() {
                if let Some(k) = &server.password_env {
                    if !passwords.contains_key(k) {
                        if let Ok(v) = std::env::var(k) {
                            if !v.is_empty() {
                                passwords.insert(k.clone(), serde_json::Value::String(v));
                            }
                        }
                    }
                }
                if let Some(label) = &server.password_keychain {
                    let key = format!("keychain:{}", label);
                    if !passwords.contains_key(&key) {
                        if let Some(v) = server.password() {
                            if !v.is_empty() {
                                passwords.insert(key, serde_json::Value::String(v));
                            }
                        }
                    }
                }
            }
        }
        serde_json::json!({
            "files": files,
            "passwords": passwords,
            "profile_files": collect_profile_files(&self.profile_dir),
        })
    }

    pub fn backup_export(&mut self, standalone: bool, cx: &mut Context<Self>) {
        let payload = self.backup_payload();
        let plain = match serde_json::to_string(&payload) {
            Ok(s) => s,
            Err(e) => {
                self.set_status(format!("Backup failed: {}", e));
                return;
            }
        };
        let (sealed, key_text) = match backup_seal_opaque(&plain, !standalone) {
            Ok(v) => v,
            Err(e) => {
                self.set_status(format!("Backup failed: {}", e));
                return;
            }
        };
        let suggested = random_filename();
        let (tx, rx) = channel::<Result<Option<(PathBuf, Option<String>)>, String>>();
        // Run the native save dialog on a worker thread: blocking the GPUI
        // event handler while Windows pumps modal messages would re-enter
        // the app borrow and panic.
        thread::spawn(move || {
            let Some(path) = rfd::FileDialog::new().set_file_name(suggested).save_file() else {
                let _ = tx.send(Ok(None));
                return;
            };
            match std::fs::write(&path, &sealed) {
                Ok(()) => {
                    let _ = tx.send(Ok(Some((path, key_text))));
                }
                Err(e) => {
                    let _ = tx.send(Err(format!("Backup failed: {}", e)));
                }
            }
        });
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(70))
                .await;
            let mut finished = false;
            let _ = this.update(cx, |app, cx| match rx.try_recv() {
                Ok(Ok(Some((path, key)))) => {
                    app.dismiss_menus();
                    if let Some(k) = key {
                        app.close_overlays();
                        app.backup_key_popup = Some(k);
                        app.set_status(
                            "Backup saved. Copy the key now; it will not be shown again.",
                        );
                    } else {
                        app.set_status(format!("Encrypted backup saved to {}", path.display()));
                    }
                    finished = true;
                    cx.notify();
                }
                Ok(Ok(None)) => {
                    app.set_status("Backup export cancelled");
                    finished = true;
                    cx.notify();
                }
                Ok(Err(e)) => {
                    app.set_status(e);
                    finished = true;
                    cx.notify();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    finished = true;
                }
            });
            if finished {
                break;
            }
        })
        .detach();
    }

    pub fn backup_import(&mut self, cx: &mut Context<Self>) {
        let (tx, rx) = channel::<Option<PathBuf>>();
        thread::spawn(move || {
            let path = rfd::FileDialog::new().pick_file();
            let _ = tx.send(path);
        });
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(70))
                .await;
            let mut finished = false;
            let _ = this.update(cx, |app, cx| match rx.try_recv() {
                Ok(Some(path)) => {
                    let bytes = std::fs::read(&path).unwrap_or_default();
                    if backup_needs_key(&bytes) {
                        app.close_overlays();
                        app.backup_key.clear();
                        app.backup_import_pending = Some(path);
                        app.focus_request = Some(FieldId::BackupKey);
                        app.set_status("Enter the backup key");
                    } else {
                        app.backup_import_path(path, None, cx);
                    }
                    finished = true;
                    cx.notify();
                }
                Ok(None) => {
                    finished = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    finished = true;
                }
            });
            if finished {
                break;
            }
        })
        .detach();
    }
    /// Prompt for/reuse the backup key field then import or re-key.
    pub fn submit_backup_key(&mut self, cx: &mut Context<Self>) {
        let key = self.backup_key.trim().to_string();
        if let Some(path) = self.backup_rekey_path.clone() {
            let bytes = std::fs::read(&path).unwrap_or_default();
            let needs = backup_needs_key(&bytes);
            if needs && key.is_empty() {
                self.backup_import_pending = Some(path);
                self.set_status("Enter the backup key to re-key this backup");
                return;
            }
            match rustbird_app::backup::rotate_saved_backup(
                &bytes,
                (!key.is_empty()).then_some(key.as_str()),
                needs,
            ) {
                Ok((new_bytes, new_key, separate)) => {
                    if let Err(e) = std::fs::write(&path, &new_bytes) {
                        self.set_status(format!("Re-key failed to write backup: {}", e));
                        return;
                    }
                    self.backup_rekey_path = None;
                    self.backup_import_pending = None;
                    self.backup_key.clear();
                    if separate {
                        if let Some(k) = new_key {
                            self.backup_key_popup = Some(k);
                        }
                        self.set_status(
                            "Backup re-keyed with a new separate key - save the new key now",
                        );
                    } else {
                        self.set_status(format!("Backup re-keyed in place: {}", path.display()));
                    }
                }
                Err(e) => {
                    self.set_status(format!("Re-key failed: {}", e));
                }
            }
        } else if let Some(path) = self.backup_import_pending.clone() {
            if key.is_empty() {
                self.backup_import_pending = Some(path);
                self.set_status("Enter the backup key");
                return;
            }
            self.backup_import_pending = None;
            self.backup_key.clear();
            self.backup_import_path(path, Some(key), cx);
        }
    }

    /// Re-key one saved backup file if it can be decrypted with the supplied
    /// or prompted key; otherwise ask for the key first.
    pub fn backup_rekey_prompt(&mut self, cx: &mut Context<Self>) {
        let (tx, rx) = channel::<Option<PathBuf>>();
        thread::spawn(move || {
            let path = rfd::FileDialog::new()
                .set_title("Choose a Rustbird backup to re-key")
                .pick_file();
            let _ = tx.send(path);
        });
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(70))
                .await;
            let mut finished = false;
            let _ = this.update(cx, |app, cx| match rx.try_recv() {
                Ok(Some(path)) => {
                    let bytes = std::fs::read(&path).unwrap_or_default();
                    if backup_needs_key(&bytes) {
                        app.backup_key.clear();
                        app.backup_import_pending = Some(path.clone());
                        app.backup_rekey_path = Some(path);
                        app.focus_request = Some(FieldId::BackupKey);
                        app.set_status("Enter this backup's current key to re-key it");
                    } else {
                        app.backup_rekey_path = Some(path.clone());
                        app.submit_backup_key(cx);
                    }
                    finished = true;
                    cx.notify();
                }
                Ok(None) => {
                    finished = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    finished = true;
                }
            });
            if finished {
                break;
            }
        })
        .detach();
    }

    pub fn backup_key_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let key = self.backup_key_popup.clone().unwrap_or_default();
        let copy_key = key.clone();
        let click_key = key.clone();
        let clean: String = key.chars().filter(|c| !c.is_whitespace()).collect();
        let mut rows = String::new();
        for (i, chunk) in clean.as_bytes().chunks(16).enumerate() {
            if i > 0 {
                rows.push('\n');
            }
            let text = String::from_utf8_lossy(chunk);
            let mut first = true;
            for group in text.as_bytes().chunks(4) {
                if !first {
                    rows.push(' ');
                }
                first = false;
                rows.push_str(&String::from_utf8_lossy(group));
            }
        }
        let cool: Hsla = rgb(0x7dd3fc).into();
        let body = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .rounded_lg()
                    .bg(p.danger_bg)
                    .border_1()
                    .border_color(p.danger.opacity(0.6))
                    .px(px(14.0))
                    .py(px(12.0))
                    .child(Icon::new(KitIcon::TriangleAlert).size(px(28.0)).text_color(p.danger))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.danger)
                                    .child("THIS KEY WILL NEVER BE SHOWN AGAIN"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.danger.opacity(0.9))
                                    .child("Save the key now. If you close this panel without copying it, this backup cannot be imported."),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.muted)
                            .child("RUSTBIRD BACKUP KEY · 256-BIT"),
                    )
                    .child(
                        div()
                            .id("backup-key-display")
                            .w_full()
                            .rounded_lg()
                            .border_1()
                            .border_color(p.danger.opacity(0.55))
                            .bg(hsla(0.0, 0.0, 0.035, 1.0))
                            .px(px(18.0))
                            .py(px(14.0))
                            .font_family("Consolas")
                            .text_size(px(19.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(px(28.0))
                            .text_color(cool)
                            .cursor_pointer()
                            .tooltip(|window, cx| Tooltip::new("Click to copy key").build(window, cx))
                            .on_click(cx.listener({
                                let click_key = click_key.clone();
                                move |app, _ev, _w, cx| {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                        click_key.clone(),
                                    ));
                                    app.set_status("Backup key copied to clipboard");
                                }
                            }))
                            .child(rows),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .justify_end()
                    .child(self.button(
                        "backup-key-copy",
                        "Copy key to clipboard",
                        BtnStyle::Primary,
                        true,
                        cx,
                        move |app, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_key.clone()));
                            app.set_status("Backup key copied to clipboard");
                        },
                    ))
                    .child(self.button(
                        "backup-key-close",
                        "I saved it — close",
                        BtnStyle::Normal,
                        true,
                        cx,
                        |app, _cx| {
                            app.backup_key_popup = None;
                        },
                    )),
            );
        self.overlay_shell(
            "Save this backup key",
            640.0,
            440.0,
            cx,
            body.into_any_element(),
        )
    }
    pub fn backup_key_input_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let input = match self.inputs.get(&FieldId::BackupKey) {
            Some(state) => div().w_full().child(Input::new(state)).into_any_element(),
            None => div().into_any_element(),
        };
        let body = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child("Enter the backup key"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child("Paste the key shown when this backup was exported."),
            )
            .child(input)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .justify_end()
                    .child(self.button(
                        "backup-key-entry-cancel",
                        "Cancel",
                        BtnStyle::Normal,
                        true,
                        cx,
                        |app, _cx| {
                            app.backup_import_pending = None;
                            app.backup_rekey_path = None;
                            app.backup_key.clear();
                        },
                    ))
                    .child(self.button(
                        "backup-key-entry-import",
                        if self.backup_rekey_path.is_some() {
                            "Re-key"
                        } else {
                            "Import"
                        },
                        BtnStyle::Primary,
                        true,
                        cx,
                        |app, cx| {
                            app.submit_backup_key(cx);
                        },
                    )),
            );
        self.overlay_shell("Backup key", 560.0, 250.0, cx, body.into_any_element())
    }

    pub fn backup_import_path(
        &mut self,
        path: std::path::PathBuf,
        key: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                self.set_status(format!("Backup read failed: {}", e));
                return;
            }
        };
        let val = match backup_open_bytes(&bytes, key.as_deref()) {
            Ok(v) => v,
            Err(e) => {
                self.set_status(format!("Import failed: {}", e));
                return;
            }
        };
        let Some(files) = val.get("files").and_then(|v| v.as_object()) else {
            self.set_status("Import failed: backup has no files");
            return;
        };
        if let Ok(current) = serde_json::to_string(&self.backup_payload()) {
            if let Ok((sealed, _)) = backup_seal_opaque(&current, false) {
                let dir = self.profile_dir.join("backups");
                let _ = std::fs::create_dir_all(&dir);
                let _ = write_atomic(&dir.join(random_filename()), &sealed);
            }
        }
        let mut count = 0usize;
        for (name, content) in files {
            if !BACKUP_FILES.contains(&name.as_str()) {
                continue;
            }
            let Some(s) = content.as_str() else {
                continue;
            };
            match rustbird_core::secure::write_profile_bytes(
                &self.profile_dir,
                &self.profile_dir.join(name),
                s.as_bytes(),
                true,
            ) {
                Ok(()) => count += 1,
                Err(e) => {
                    self.set_status(format!("Import failed on {}: {}", name, e));
                    return;
                }
            }
        }
        let mut env_updates: Vec<(String, String)> = Vec::new();
        if let Some(pws) = val.get("passwords").and_then(|v| v.as_object()) {
            for (k, v) in pws {
                let Some(s) = v.as_str() else {
                    continue;
                };
                if let Some(label) = k.strip_prefix("keychain:") {
                    let _ = rustbird_core::keychain_set(label, s);
                    continue;
                }
                let valid_key =
                    !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                if valid_key && !s.is_empty() {
                    std::env::set_var(k, s);
                    env_updates.push((k.clone(), s.to_string()));
                }
            }
        }
        if !env_updates.is_empty() {
            if let Err(e) = write_profile_env(&self.profile_dir, &env_updates) {
                self.set_status(format!("Passwords restored, but .env write failed: {}", e));
                return;
            }
        }
        if let Some(profile_files) = val.get("profile_files") {
            match restore_profile_files(&self.profile_dir, profile_files) {
                Ok(n) => count += n,
                Err(e) => {
                    self.set_status(format!("Profile restore failed: {}", e));
                    return;
                }
            }
        }
        self.profile = Profile::load(&self.profile_dir);
        self.address_book = AddressBook::load(&self.profile_dir);
        self.settings = GuiSettings::load(&self.profile_dir);
        self.saved_searches = SavedSearches::load(&self.profile_dir);
        self.signatures = signature::load_signatures(&self.profile_dir);
        self.store
            .set_encryption_mode(self.settings.encryption_mode());
        self.store.set_storage_format(self.settings.storage_format);
        self.new_account_form();
        self.reading_cache = None;
        self.applied_mode = None;
        self.reload_calendars();
        self.refresh_folders();
        self.set_status(format!("Imported {} file(s) from encrypted backup", count));
        cx.notify();
    }

    fn security_picker(
        &self,
        current: Security,
        prefix: &'static str,
        cx: &mut Context<Self>,
        set: impl Fn(&mut DesignApp, Security) + 'static + Copy,
    ) -> gpui::AnyElement {
        let mut row = div().flex().flex_row().gap_1();
        for (sec, label) in [
            (Security::Plain, "Plain"),
            (Security::StartTls, "STARTTLS"),
            (Security::Tls, "SSL/TLS"),
        ] {
            let id: &'static str = match (prefix, sec) {
                ("imap", Security::Plain) => "sec-imap-plain",
                ("imap", Security::StartTls) => "sec-imap-starttls",
                ("imap", _) => "sec-imap-tls",
                ("smtp", Security::Plain) => "sec-smtp-plain",
                ("smtp", Security::StartTls) => "sec-smtp-starttls",
                _ => "sec-smtp-tls",
            };
            row =
                row.child(self.chip(id, label, current == sec, cx, move |app, _cx| set(app, sec)));
        }
        row.into_any_element()
    }

    fn sync_interval_row(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let cur = self.settings.sync_interval_minutes;
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(12.0))
            .py(px(9.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .text_sm()
                            .text_color(p.fg)
                            .child("Automatic sync interval"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Periodically run Get Messages while the app is open."),
                    ),
            );
        for (mins, label) in [
            (0u32, "Off"),
            (1, "1 min"),
            (5, "5 min"),
            (10, "10 min"),
            (15, "15 min"),
            (30, "30 min"),
        ] {
            row = row.child(self.chip(
                SharedString::from(format!("sync-int-{}", mins)),
                label,
                cur == mins,
                cx,
                move |app, cx| app.set_sync_interval(mins, cx),
            ));
        }
        row.into_any_element()
    }

    pub fn settings_tab(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = palette(cx);
        let s = self.settings.clone();
        let junk_counts = {
            let f = SpamFilter::load(&self.profile_dir);
            (f.ham_msgs, f.spam_msgs)
        };
        let current = self.settings_section;

        // Left category sidebar (Thunderbird-style Settings navigation).
        let mut sidebar = div()
            .flex()
            .flex_col()
            .w(px(210.0))
            .flex_none()
            .h_full()
            .bg(p.sidebar)
            .border_r_1()
            .border_color(p.border)
            .py(px(12.0))
            .px(px(8.0))
            .gap(px(2.0))
            .child(
                div()
                    .px(px(10.0))
                    .pb(px(6.0))
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.muted)
                    .child("SETTINGS"),
            );
        for sec in SettingsSection::ALL {
            let active = current == sec;
            sidebar = sidebar.child(
                div()
                    .id(SharedString::from(format!("settings-nav-{:?}", sec)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(10.0))
                    .h(px(32.0))
                    .flex_none()
                    .rounded_md()
                    .cursor_pointer()
                    .when(active, |d| d.bg(p.accent.opacity(0.14)))
                    .when(!active, |d| d.hover(|st| st.bg(p.hover)))
                    .on_click(cx.listener(move |app, _ev, _w, cx| {
                        app.settings_section = sec;
                        cx.notify();
                    }))
                    .child(Icon::new(sec.icon()).size(px(15.0)).text_color(if active {
                        p.accent
                    } else {
                        p.muted
                    }))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if active { p.accent } else { p.fg })
                            .child(sec.label()),
                    ),
            );
        }

        let mut content = div()
            .flex()
            .flex_col()
            .gap_2()
            .px(px(24.0))
            .py(px(16.0))
            .w_full();

        match current {
            SettingsSection::General => {
                content = content
                    .child(settings_section(&p, "General"))
                    .child(self.toggle_row(
                        "set-mark-read",
                        "Mark messages as read when opened",
                        "Selecting a message clears its unread flag.",
                        s.mark_read_on_open,
                        cx,
                        |app, _cx| {
                            app.settings.mark_read_on_open = !app.settings.mark_read_on_open;
                            app.save_settings();
                        },
                    ))
                    .child(self.toggle_row(
                        "set-confirm-delete",
                        "Confirm before moving",
                        "Ask for confirmation before moving a message to Trash.",
                        s.confirm_delete,
                        cx,
                        |app, _cx| {
                            app.settings.confirm_delete = !app.settings.confirm_delete;
                            app.save_settings();
                        },
                    ))
                    .child(self.toggle_row(
                        "set-auto-sync",
                        "Sync on startup",
                        "Get Messages runs once when the app opens.",
                        s.auto_sync_on_startup,
                        cx,
                        |app, _cx| {
                            app.settings.auto_sync_on_startup =
                                !app.settings.auto_sync_on_startup;
                            if app.settings.auto_sync_on_startup {
                                app.auto_sync_done = false;
                            }
                            app.save_settings();
                        },
                    ))
                    .child(self.sync_interval_row(cx))
                    .child(self.toggle_row(
                        "set-idle-watch",
                        "Push mail (IMAP IDLE)",
                        "Watch INBOX with IMAP IDLE and sync automatically when new mail arrives. Takes effect immediately.",
                        s.idle_watch_enabled,
                        cx,
                        |app, _cx| {
                            app.settings.idle_watch_enabled = !app.settings.idle_watch_enabled;
                            if app.settings.idle_watch_enabled {
                                app.start_idle_watcher();
                            } else {
                                app.idle_rx = None;
                            }
                            app.save_settings();
                        },
                    ))
                    .child(self.toggle_row(
                        "set-mcp",
                        "Enable MCP server",
                        &format!(
                            "Let AI agents search mail and calendar events over http://127.0.0.1:{}/mcp. Read-only, this device only; edit mcp_port in settings.json to change the port.",
                            s.mcp_port
                        ),
                        s.mcp_enabled,
                        cx,
                        |app, _cx| {
                            app.settings.mcp_enabled = !app.settings.mcp_enabled;
                            if app.settings.mcp_enabled {
                                app.start_mcp();
                            } else {
                                app.stop_mcp();
                                app.set_status("MCP server stopped");
                            }
                            app.save_settings();
                        },
                    ))
                    .child(self.toggle_row(
                        "set-html-default",
                        "Show HTML source by default",
                        "Expand the HTML source block in the reading pane.",
                        s.show_html_default,
                        cx,
                        |app, _cx| {
                            app.settings.show_html_default = !app.settings.show_html_default;
                            app.show_html_source = app.settings.show_html_default;
                            app.save_settings();
                        },
                    ))
                    .child(self.toggle_row(
                        "set-body-plain",
                        "Show HTML mail as plain text",
                        "Ignore the HTML part of multipart mail.",
                        s.body_as_plain_text,
                        cx,
                        |app, _cx| {
                            app.settings.body_as_plain_text = !app.settings.body_as_plain_text;
                            app.reading_cache = None;
                            app.save_settings();
                        },
                    ));
            }
            SettingsSection::Appearance => {
                content = content
                    .child(settings_section(&p, "Appearance"))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .px(px(12.0))
                            .py(px(9.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(div().text_sm().text_color(p.fg).child("Theme"))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("System follows your OS appearance; Light and Dark always use that mode."),
                                    ),
                            )
                            .child(self.chip(
                                "theme-system",
                                "System",
                                s.theme == ThemePref::System,
                                cx,
                                |app, cx| app.set_theme_pref(ThemePref::System, cx),
                            ))
                            .child(self.chip(
                                "theme-light",
                                "Light",
                                s.theme == ThemePref::Light,
                                cx,
                                |app, cx| app.set_theme_pref(ThemePref::Light, cx),
                            ))
                            .child(self.chip(
                                "theme-dark",
                                "Dark",
                                s.theme == ThemePref::Dark,
                                cx,
                                |app, cx| app.set_theme_pref(ThemePref::Dark, cx),
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .px(px(12.0))
                            .py(px(9.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(div().text_sm().text_color(p.fg).child("Date format"))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Friendly shows the time for today and weekdays for recent mail; Day/Month/Year shows dates without leading zeros."),
                                    ),
                            )
                            .child(self.chip(
                                "date-friendly",
                                "Friendly",
                                s.date_format == DateFormat::Friendly,
                                cx,
                                |app, _cx| {
                                    app.settings.date_format = DateFormat::Friendly;
                                    app.save_settings();
                                },
                            ))
                            .child(self.chip(
                                "date-dmy",
                                "Day/Month/Year",
                                s.date_format == DateFormat::Dmy,
                                cx,
                                |app, _cx| {
                                    app.settings.date_format = DateFormat::Dmy;
                                    app.save_settings();
                                },
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .px(px(12.0))
                            .py(px(9.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(p.fg)
                                            .child("Link URL location"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Where hovering an email link shows its URL in the status bar: left replaces the status text, right replaces the account and folder counts."),
                                    ),
                            )
                            .child(self.chip(
                                "link-status-left",
                                "Left",
                                s.link_status_location == LinkStatusLocation::Left,
                                cx,
                                |app, _cx| {
                                    app.settings.link_status_location = LinkStatusLocation::Left;
                                    app.save_settings();
                                },
                            ))
                            .child(self.chip(
                                "link-status-right",
                                "Right",
                                s.link_status_location == LinkStatusLocation::Right,
                                cx,
                                |app, _cx| {
                                    app.settings.link_status_location = LinkStatusLocation::Right;
                                    app.save_settings();
                                },
                            )),
                    )
                    .child(self.toggle_row(
                        "set-all-accounts",
                        "Show All accounts",
                        "Group merged Inbox, Sent, Drafts and Trash folders from every account at the top of the folder pane.",
                        s.show_all_accounts,
                        cx,
                        |app, cx| {
                            app.settings.show_all_accounts = !app.settings.show_all_accounts;
                            app.save_settings();
                            if !app.settings.show_all_accounts
                                && (app.selected_account.as_deref() == Some(ALL_ACCOUNTS_ID)
                                    || is_all_accounts_folder(&app.selected_folder))
                            {
                                app.selected_account = None;
                                if let Some(f) = app.default_folder() {
                                    app.selected_folder = f;
                                } else {
                                    app.selected_folder = FOLDER_INBOX.to_string();
                                }
                                app.refresh_messages();
                                cx.notify();
                            }
                        },
                    ))
                    .child(self.toggle_row(
                        "set-size-column",
                        "Show Size",
                        "Show each message's disk size in a Size column in the message list.",
                        s.show_size_column,
                        cx,
                        |app, _cx| {
                            app.settings.show_size_column = !app.settings.show_size_column;
                            app.save_settings();
                        },
                    ))
                    .child(self.toggle_row(
                        "set-attachments-comprehensive",
                        "Comprehensive attachment design",
                        "Show attachments in a detailed footer pane with file type and size. Off shows compact chips.",
                        s.comprehensive_attachments,
                        cx,
                        |app, _cx| {
                            app.settings.comprehensive_attachments =
                                !app.settings.comprehensive_attachments;
                            app.save_settings();
                        },
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .px(px(12.0))
                            .py(px(9.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(div().text_sm().text_color(p.fg).child("Mail layout"))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Reset pane widths to Thunderbird defaults, or reset column widths only. Double-click a column divider to auto-fit it."),
                                    ),
                            )
                            .child(self.button(
                                "layout-reset",
                                "Reset layout",
                                BtnStyle::Normal,
                                true,
                                cx,
                                |app, cx| {
                                    app.reset_layout(false);
                                    cx.notify();
                                },
                            ))
                            .child(self.button(
                                "columns-reset",
                                "Reset columns",
                                BtnStyle::Normal,
                                true,
                                cx,
                                |app, cx| {
                                    app.reset_layout(true);
                                    cx.notify();
                                },
                            )),
                    );
            }
            SettingsSection::Junk => {
                content = content
                    .child(settings_section(&p, "Junk filtering"))
                    .child(self.toggle_row(
                        "set-junk-filter",
                        "Filter junk mail automatically",
                        "Adaptive filter on new mail; address-book senders are never junked.",
                        s.junk_filter_enabled,
                        cx,
                        |app, _cx| {
                            app.settings.junk_filter_enabled = !app.settings.junk_filter_enabled;
                            app.save_settings();
                        },
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .px(px(12.0))
                            .py(px(9.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(p.fg)
                                            .child("Junk training data"),
                                    )
                                    .child(div().text_xs().text_color(p.muted).child(format!(
                                        "{} ham / {} spam messages trained.",
                                        junk_counts.0, junk_counts.1
                                    ))),
                            )
                            .child(self.button(
                                "set-junk-reset",
                                "Reset",
                                BtnStyle::Normal,
                                true,
                                cx,
                                |app, _cx| {
                                    let mut filter = SpamFilter::load(&app.profile_dir);
                                    filter.reset();
                                    let _ = filter.save(&app.profile_dir);
                                    app.set_status("Junk training data reset");
                                },
                            )),
                    );
            }
            SettingsSection::Storage => {
                let storage_format = s.storage_format;
                let mode_label = match s.encryption_mode() {
                    EncryptionMode::None => "None (plain text)",
                    EncryptionMode::Aes128Gcm => "AES-128-GCM",
                    EncryptionMode::Aes256Gcm => "AES-256-GCM",
                };
                let last_rot = self.store.last_rotation();
                let last_rot_text = match last_rot {
                    Some(m) => format!(
                        "{} · {} · {} folder(s), {} message(s), {} · {} ms",
                        rustbird_mime::format_date(m.last_rotated),
                        if m.kind == "rewrite" {
                            "full rewrite"
                        } else {
                            "envelope rotation"
                        },
                        m.folders,
                        m.messages,
                        fmt_size(m.bytes),
                        m.duration_ms
                    ),
                    None => "Not rotated yet".to_string(),
                };
                let key_path = self.store.key_path();
                content = content
                    .child(settings_section(&p, "Storage"))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .rounded_lg()
                            .border_1()
                            .border_color(p.border)
                            .px(px(12.0))
                            .py(px(10.0))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.fg)
                                    .child("Storage format"),
                            )
                            .child(
                                div()
                                    .pb(px(4.0))
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Choosing a format immediately converts every folder and removes the other format's files."),
                            )
                            .child(self.storage_option(
                                "storage-cas",
                                "CAS + lossless recompression (deduplicated, compressed)",
                                "",
                                storage_format == StorageFormat::Cas,
                                cx,
                                |app, cx| {
                                    app.change_storage_format(StorageFormat::Cas, cx);
                                },
                            ))
                            .child(self.storage_option(
                                "storage-parquet",
                                "Parquet (Slower but saves more disk space)",
                                "",
                                storage_format == StorageFormat::Parquet,
                                cx,
                                |app, cx| {
                                    app.change_storage_format(StorageFormat::Parquet, cx);
                                },
                            ))
                            .child(self.storage_option(
                                "storage-parquet-duckdb",
                                "Parquet + DuckDB (SQL-queryable, saves disk space)",
                                "",
                                storage_format == StorageFormat::ParquetDuckDb,
                                cx,
                                |app, cx| {
                                    app.change_storage_format(StorageFormat::ParquetDuckDb, cx);
                                },
                            ))
                            .child(self.storage_option(
                                "storage-mbox",
                                "Mbox (Thunderbird-compatible single file)",
                                "",
                                storage_format == StorageFormat::Mbox,
                                cx,
                                |app, cx| {
                                    app.change_storage_format(StorageFormat::Mbox, cx);
                                },
                            ))
                            .child(self.storage_option(
                                "storage-folder",
                                "Message files (.eml) (Portable, many small files)",
                                "",
                                storage_format == StorageFormat::Folder,
                                cx,
                                |app, cx| {
                                    app.change_storage_format(StorageFormat::Folder, cx);
                                },
                            ))
                            .child(self.storage_option(
                                "storage-sqlite",
                                "SQLite (Fast single database)",
                                "",
                                storage_format == StorageFormat::Sqlite,
                                cx,
                                |app, cx| {
                                    app.change_storage_format(StorageFormat::Sqlite, cx);
                                },
                            ))                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .rounded_lg()
                            .border_1()
                            .border_color(p.border)
                            .px(px(12.0))
                            .py(px(10.0))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.fg)
                                    .child("Encryption"),
                            )
                            .child(
                                div()
                                    .pb(px(4.0))
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("How message bodies and saved profile data are protected at rest."),
                            )
                            .child(self.storage_option(
                                "storage-enc-aes256",
                                "AES-256-GCM (All emails encrypted with SHA-256)",
                                "",
                                s.encryption_mode() == EncryptionMode::Aes256Gcm,
                                cx,
                                |app, _cx| {
                                    app.settings
                                        .set_encryption_mode(EncryptionMode::Aes256Gcm);
                                    app.store.set_encryption_mode(EncryptionMode::Aes256Gcm);
                                    app.save_settings();
                                },
                            ))
                            .child(self.storage_option(
                                "storage-enc-aes128",
                                "AES-128-GCM (lower encryption, faster)",
                                "",
                                s.encryption_mode() == EncryptionMode::Aes128Gcm,
                                cx,
                                |app, _cx| {
                                    app.settings
                                        .set_encryption_mode(EncryptionMode::Aes128Gcm);
                                    app.store.set_encryption_mode(EncryptionMode::Aes128Gcm);
                                    app.save_settings();
                                },
                            ))
                            .child(self.storage_option(
                                "storage-enc-none",
                                "None (plain text, fastest)",
                                "",
                                s.encryption_mode() == EncryptionMode::None,
                                cx,
                                |app, _cx| {
                                    app.settings.set_encryption_mode(EncryptionMode::None);
                                    app.store.set_encryption_mode(EncryptionMode::None);
                                    app.save_settings();
                                },
                            ))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.fg)
                                    .pt(px(8.0))
                                    .child("Key management & recovery"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(format!("Current encryption: {mode_label} · Data key wrapped by the profile master key (envelope encryption)")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(format!("Last rotation: {last_rot_text}")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(format!("Key file: {}", key_path.display())),
                            )
                            .child(
                                div()
                                    .rounded_md()
                                    .bg(p.danger_bg)
                                    .px(px(8.0))
                                    .py(px(6.0))
                                    .text_xs()
                                    .text_color(p.danger)
                                    .child("Losing Mail/.rustbird-key makes encrypted mail and saved profile data (accounts, settings, contacts, calendars, signatures, OAuth tokens and .env credentials) unrecoverable. Export a recovery key and store it offline."),
                            )
                            .when(self.key_export_note.is_some(), |d| {
                                d.child(
                                    div()
                                        .text_xs()
                                        .text_color(p.accent)
                                        .child(format!(
                                            "Recovery key exported: {}",
                                            self.key_export_note.clone().unwrap_or_default()
                                        )),
                                )
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .pt(px(2.0))
                                    .child(self.button(
                                        "storage-rotate-dialog",
                                        "Rotate encryption key...",
                                        BtnStyle::Normal,
                                        self.pending.is_none(),
                                        cx,
                                        |app, cx| app.open_key_rotation_dialog(cx),
                                    ))
                                    .child(self.button(
                                        "storage-full-rewrite",
                                        "Re-encrypt / repair...",
                                        BtnStyle::Normal,
                                        self.pending.is_none(),
                                        cx,
                                        |app, cx| app.open_key_rotation_dialog(cx),
                                    ))
                                    .child(self.button(
                                        "storage-export-recovery",
                                        "Export recovery key...",
                                        BtnStyle::Normal,
                                        true,
                                        cx,
                                        |app, cx| app.export_recovery_key(cx),
                                    )),
                            ),
                    );
            }
            SettingsSection::ProfileBackup => {
                content = content
                    .child(settings_section(&p, "Backup & Profile"))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .rounded_lg()
                            .border_1()
                            .border_color(p.border)
                            .px(px(12.0))
                            .py(px(10.0))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.fg)
                                    .child("Encrypted + compressed profile backup"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Saves your profile data - settings, accounts, contacts, calendars, signatures, saved searches and saved passwords - encrypted and high-compression compressed into one file. Local mail folders and the search index stay on this computer."),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Backup encryption uses independent random keys: rotating the mail-store key never invalidates or rewrites old backup exports. To re-key old backups, import them and export a new encrypted backup (or use the recovery key exported from Storage)."),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(self.button(
                                        "set-backup-standalone",
                                        "Export single file",
                                        BtnStyle::Normal,
                                        true,
                                        cx,
                                        |app, cx| app.backup_export(true, cx),
                                    ))
                                    .child(self.button(
                                        "set-backup-separate",
                                        "Export and key",
                                        BtnStyle::Primary,
                                        true,
                                        cx,
                                        |app, cx| app.backup_export(false, cx),
                                    ))
                                    .child(div().flex_1())
                                    .child(self.button(
                                        "set-backup-import",
                                        "Import backup",
                                        BtnStyle::Normal,
                                        true,
                                        cx,
                                        |app, cx| app.backup_import(cx),
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Single file: one encrypted file with the key embedded - convenient, but anyone who gets that file can open it (less safe).")
                                    .child("Export and key: the backup file AND a separate key are two different things. This is safer - the backup alone cannot be opened without the separate key; store the key apart from the backup file."),
                            ),
                    )
                    .child(settings_section(&p, "Profile folder & mail archive"))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .px(px(12.0))
                            .py(px(9.0))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(self.profile_dir.display().to_string()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(self.button(
                                        "set-backup-rekey",
                                        "Re-key saved backup...",
                                        BtnStyle::Normal,
                                        true,
                                        cx,
                                        |app, cx| app.backup_rekey_prompt(cx),
                                    ))
                                    .child(self.button(
                                        "set-import-thunderbird",
                                        "Import Thunderbird",
                                        BtnStyle::Normal,
                                        true,
                                        cx,
                                        |app, cx| app.import_thunderbird(cx),
                                    ))
                                    .child(self.button(
                                        "set-import-mbox",
                                        "Import .mbox mailbox",
                                        BtnStyle::Normal,
                                        true,
                                        cx,
                                        |app, cx| app.import_mbox(cx),
                                    ))
                                    .child(self.button(
                                        "set-export-mbox",
                                        "Export folder as .mbox",
                                        BtnStyle::Normal,
                                        true,
                                        cx,
                                        |app, cx| app.export_folder(cx),
                                    ))
                                    .child(self.button(
                                        "set-about",
                                        "About Rustbird",
                                        BtnStyle::Quiet,
                                        true,
                                        cx,
                                        |app, _cx| {
                                            app.show_about = true;
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Import Thunderbird imports accounts/identities, mail folders and saved PDF signatures from a detected Thunderbird profile (or lets you choose one). Import .mbox adds a single mailbox file to Inbox; Export saves the selected folder as an .mbox archive (messages only)."),
                            ),
                    );
            }
            SettingsSection::Accounts => {
                let editing = self.account_edit_id.is_some();
                // Left column: account list with reorder buttons.
                let mut acc_list = div()
                    .id("acct-list")
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .w(px(260.0))
                    .flex_none()
                    .pr(px(12.0))
                    .border_r_1()
                    .border_color(p.border)
                    .on_drag_move(
                        cx.listener(|app, ev: &gpui::DragMoveEvent<String>, _w, cx| {
                            if !ev.bounds.contains(&ev.event.position)
                                && app.account_drag_target.is_some()
                            {
                                app.account_drag_target = None;
                                cx.notify();
                            }
                        }),
                    );
                if self.profile.accounts.is_empty() {
                    acc_list = acc_list.child(
                        div()
                            .py(px(6.0))
                            .text_xs()
                            .text_color(p.muted)
                            .child("No accounts yet."),
                    );
                }
                for (acc_idx, a) in self.profile.accounts.iter().enumerate() {
                    let selected = self.account_edit_id.as_deref() == Some(a.id.as_str());
                    let is_drag_target = self.account_drag_target.as_deref() == Some(a.id.as_str());
                    let aid = a.id.clone();
                    let aid_up = a.id.clone();
                    let aid_down = a.id.clone();
                    let drag_id = a.id.clone();
                    let hover_id = a.id.clone();
                    let drop_idx = acc_idx;
                    let can_up = acc_idx > 0;
                    let can_down = acc_idx + 1 < self.profile.accounts.len();
                    let display = if a.name.is_empty() {
                        a.email.clone()
                    } else {
                        a.name.clone()
                    };
                    let drag_label = display.clone();
                    let drag_email = a.email.clone();
                    let row = div()
                        .id(SharedString::from(format!("acct-item-{}", a.id)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded_md()
                        .border_1()
                        .border_color(if is_drag_target {
                            p.accent.opacity(0.45)
                        } else {
                            p.border.opacity(0.0)
                        })
                        .cursor_pointer()
                        .when(selected, |d| d.bg(p.accent.opacity(0.14)))
                        .when(!selected && !is_drag_target, |d| {
                            d.hover(|st| st.bg(p.hover))
                        })
                        .when(is_drag_target, |d| d.bg(p.soft).opacity(0.72))
                        .on_drag(drag_id.clone(), move |_id, _offset, _window, cx| {
                            let name = drag_label.clone();
                            let email = drag_email.clone();
                            cx.new(|_| AccountDragPreview { name, email })
                        })
                        .on_drag_move(cx.listener(
                            move |app, ev: &gpui::DragMoveEvent<String>, _w, cx| {
                                if !ev.bounds.contains(&ev.event.position) {
                                    return;
                                }
                                let dragged = ev.drag(cx);
                                let next = if dragged.as_str() == hover_id.as_str() {
                                    None
                                } else {
                                    Some(hover_id.clone())
                                };
                                if app.account_drag_target != next {
                                    app.account_drag_target = next;
                                    cx.notify();
                                }
                            },
                        ))
                        .on_drop(cx.listener(move |app, id: &String, _window, cx| {
                            app.account_drag_target = None;
                            app.reorder_account_dragged(id, drop_idx);
                            cx.notify();
                        }))
                        .on_click(cx.listener(move |app, _ev, _w, cx| {
                            app.account_drag_target = None;
                            app.edit_account(&aid);
                            cx.notify();
                        }))
                        .child(self.avatar(&display, 26.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .truncate()
                                        .text_sm()
                                        .font_weight(if selected {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(if is_drag_target { p.muted } else { p.fg })
                                        .child(display),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(a.email.clone()),
                                )
                                .child({
                                    let auth = rustbird_app::accounts::account_auth_state(
                                        &self.profile_dir,
                                        a,
                                    );
                                    let sync_err = self.sync_errors.get(&a.id).cloned();
                                    let test_note = self.last_account_test.get(&a.id).cloned();
                                    // Working accounts show plain "OK" text with no
                                    // green/status light (working is expected). Only
                                    // problems or failed tests get a coloured indicator.
                                    let test_failed = test_note
                                        .as_deref()
                                        .is_some_and(|n| !n.to_ascii_lowercase().contains("succeeded"));
                                    if auth == rustbird_app::accounts::AuthState::Ok
                                        && sync_err.is_none()
                                        && !test_failed
                                    {
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(p.muted)
                                            .child("OK")
                                            .into_any_element()
                                    } else {
                                        let auth_color = match auth {
                                            rustbird_app::accounts::AuthState::Ok => p.accent,
                                            rustbird_app::accounts::AuthState::PasswordMissing
                                            | rustbird_app::accounts::AuthState::OAuthRequired => {
                                                p.danger
                                            }
                                            rustbird_app::accounts::AuthState::AppPasswordRequired => {
                                                p.fg
                                            }
                                        };
                                        let label = sync_err
                                            .as_ref()
                                            .map(|_| "Sync failed".to_string())
                                            .unwrap_or_else(|| auth.label().to_string());
                                        let mut detail = format!("{}: {}", auth.label(), auth.detail());
                                        if let Some(err) = &sync_err {
                                            detail.push_str(&format!("\nSync error: {}", err));
                                        }
                                        if let Some(note) = &test_note {
                                            detail.push_str(&format!("\nLast test: {}", note));
                                        }
                                        let detail = wrap_tooltip_text(&detail);
                                        let problem_id = a.id.clone();
                                        div()
                                            .id(SharedString::from(format!("acct-auth-{}", a.id)))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.0))
                                            .cursor_pointer()
                                            .tooltip(move |window, cx| {
                                                Tooltip::new(detail.clone()).build(window, cx)
                                            })
                                            .on_click(cx.listener(move |app, _ev, _w, cx| {
                                                cx.stop_propagation();
                                                app.open_account_problem(Some(&problem_id), cx);
                                            }))
                                            .child(
                                                div()
                                                    .w(px(6.0))
                                                    .h(px(6.0))
                                                    .rounded_full()
                                                    .bg(auth_color),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(auth_color)
                                                    .child(label),
                                            )
                                            .into_any_element()
                                    }
                                }),
                        )
                        .child(self.icon_button(
                            SharedString::from(format!("acct-up-{}", a.id)),
                            KitIcon::ArrowUp,
                            "Move account up",
                            can_up,
                            cx,
                            move |app, _cx| app.move_account(&aid_up, -1),
                        ))
                        .child(self.icon_button(
                            SharedString::from(format!("acct-down-{}", a.id)),
                            KitIcon::ArrowDown,
                            "Move account down",
                            can_down,
                            cx,
                            move |app, _cx| app.move_account(&aid_down, 1),
                        ));
                    acc_list = acc_list.child(row);
                }
                acc_list = acc_list.child(div().pt(px(6.0)).child(self.button(
                    "acct-new",
                    "Add account",
                    BtnStyle::Normal,
                    true,
                    cx,
                    |app, _cx| app.new_account_form(),
                )));
                if !self.sync_errors.is_empty() {
                    acc_list =
                        acc_list.child(div().pt(px(4.0)).text_xs().text_color(p.danger).child(
                            format!("{} account(s) failed last sync", self.sync_errors.len()),
                        ));
                }
                acc_list = acc_list.child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .pt(px(4.0))
                        .child(self.button(
                            "acct-retry-failed",
                            "Retry failed accounts",
                            BtnStyle::Normal,
                            !self.sync_errors.is_empty() && self.pending.is_none(),
                            cx,
                            |app, cx| app.retry_failed_accounts(cx),
                        ))
                        .child(self.button(
                            "acct-sync-details",
                            "Sync details",
                            BtnStyle::Quiet,
                            true,
                            cx,
                            |app, _cx| {
                                app.show_sync_details = true;
                            },
                        )),
                );

                // Right column: compact account form.
                let mut form = div()
                    .id("acct-form-scroll")
                    .track_scroll(&self.account_scroll)
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .flex_1()
                    .min_w_0()
                    .pl(px(16.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .pb(px(2.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.fg)
                                            .child(if editing {
                                                "Edit account"
                                            } else {
                                                "Add account"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(if editing {
                                                "Change the identity, servers or sign-in, then save."
                                            } else {
                                                "Fill in the fields below to add a new account."
                                            }),
                                    ),
                            )
                            .when(editing, |d| {
                                d.child(self.button(
                                    "acct-remove",
                                    "Remove",
                                    BtnStyle::Danger,
                                    true,
                                    cx,
                                    |app, _cx| {
                                        if let Some(id) = app.account_edit_id.clone() {
                                            app.profile.accounts.retain(|x| x.id != id);
                                            let _ = app.profile.save(&app.profile_dir.clone());
                                            app.new_account_form();
                                            app.set_status("Account removed");
                                        }
                                    },
                                ))
                            }),
                    )
                    .child(settings_section(&p, "Identity"))
                    .child(self.field_row("Your name:", FieldId::AcctName, "acct-name", cx))
                    .child(self.field_row("Email address:", FieldId::AcctEmail, "acct-email", cx))
                    .child(self.field_row(
                        "Signature:",
                        FieldId::AcctSignature,
                        "acct-signature",
                        cx,
                    ))
                    .child(settings_section(&p, "Incoming mail server"))
                    .child(self.field_row("IMAP server:", FieldId::ImapHost, "acct-imap-host", cx))
                    .child(self.field_row("IMAP user:", FieldId::ImapUser, "acct-imap-user", cx))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .w(px(120.0))
                                    .flex_none()
                                    .text_sm()
                                    .text_color(p.muted)
                                    .child("IMAP security:"),
                            )
                            .child(self.security_picker(
                                self.account_form.imap_sec,
                                "imap",
                                cx,
                                |app, sec| app.account_form.imap_sec = sec,
                            )),
                    )
                    .child(settings_section(&p, "Outgoing mail server"))
                    .child(self.field_row("SMTP server:", FieldId::SmtpHost, "acct-smtp-host", cx))
                    .child(self.field_row("SMTP user:", FieldId::SmtpUser, "acct-smtp-user", cx))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .w(px(120.0))
                                    .flex_none()
                                    .text_sm()
                                    .text_color(p.muted)
                                    .child("SMTP security:"),
                            )
                            .child(self.security_picker(
                                self.account_form.smtp_sec,
                                "smtp",
                                cx,
                                |app, sec| app.account_form.smtp_sec = sec,
                            )),
                    )
                    .child(settings_section(&p, "Sign-in and passwords"))
                    .child(self.field_row(
                        "Password env var:",
                        FieldId::PasswordEnv,
                        "acct-pw-env",
                        cx,
                    ))
                    .child(
                        div()
                            .pl(px(132.0))
                            .text_xs()
                            .text_color(p.muted)
                            .child("This field only names the environment variable (or .env entry) holding the password. The password itself is never stored in accounts.json. If Thunderbird is signed in on this PC, its saved passwords and OAuth refresh tokens are imported automatically into encrypted .env/oauth.json."),
                    )
                    .child(self.field_row(
                        "Set app password:",
                        FieldId::AcctPassword,
                        "acct-password",
                        cx,
                    ))
                    .child(
                        div()
                            .pl(px(132.0))
                            .text_xs()
                            .text_color(p.muted)
                            .child("Masked field saved only to the encrypted <profile>/.env under the env var above (or a derived PW_<ACCOUNT>_MAIL name). Never written to accounts.json."),
                    )
                    .child(self.field_row(
                        "OAuth client ID:",
                        FieldId::OauthClientId,
                        "acct-oauth-id",
                        cx,
                    ))
                    .child(self.field_row(
                        "OAuth secret env:",
                        FieldId::OauthSecretEnv,
                        "acct-oauth-secret",
                        cx,
                    ))
                    .child(settings_section(&p, "Advanced"))
                    .child(self.field_row(
                        "Exclude folders:",
                        FieldId::ExcludeFolders,
                        "acct-exclude",
                        cx,
                    ));
                if !self.account_form.error.is_empty() {
                    form = form.child(
                        div()
                            .rounded_md()
                            .bg(p.danger_bg)
                            .px(px(10.0))
                            .py(px(7.0))
                            .text_xs()
                            .text_color(p.danger)
                            .child(self.account_form.error.clone()),
                    );
                }
                form = form
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .pt(px(6.0))
                            .child(self.button(
                                "acct-add",
                                if editing { "Save changes" } else { "Add account" },
                                BtnStyle::Primary,
                                self.pending.is_none(),
                                cx,
                                |app, _cx| app.add_account_from_form(),
                            ))
                            .child(self.button(
                                "acct-oauth",
                                &format!(
                                    "Sign in with {}.",
                                    form_oauth_provider(&self.account_form).label()
                                ),
                                BtnStyle::Normal,
                                self.pending.is_none(),
                                cx,
                                |app, cx| app.start_oauth_signin(cx),
                            ))
                            .child(self.button(
                                "acct-test-login",
                                "Test login",
                                BtnStyle::Normal,
                                self.pending.is_none(),
                                cx,
                                |app, cx| {
                                    if let Some(id) = app.account_edit_id.clone() {
                                        app.test_account_login(&id, cx);
                                    } else {
                                        app.account_form.error =
                                            "Save the account before testing login.".into();
                                    }
                                },
                            ))
                            .child(self.button(
                                "acct-tb-signins",
                                "Import Thunderbird sign-ins",
                                BtnStyle::Normal,
                                self.pending.is_none(),
                                cx,
                                |app, cx| app.import_thunderbird_credentials(cx),
                            ))
                            .child(self.button(
                                "acct-gmail",
                                "Add Gmail (one click)",
                                BtnStyle::Normal,
                                self.pending.is_none(),
                                cx,
                                |app, cx| app.start_oauth_oneclick(OAuthProvider::Google, cx),
                            ))
                            .child(self.button(
                                "acct-outlook",
                                "Add Outlook (one click)",
                                BtnStyle::Normal,
                                self.pending.is_none(),
                                cx,
                                |app, cx| app.start_oauth_oneclick(OAuthProvider::Microsoft, cx),
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("The password is read from the named env var at sync/send time and is not written to accounts.json. OAuth tokens live in the encrypted <profile>/oauth.json."),
                    );
                let oauth_provider = form_oauth_provider(&self.account_form);
                let (oauth_ready, oauth_steps) =
                    rustbird_app::accounts::oauth_guide(&self.profile_dir, oauth_provider);
                form = form.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .rounded_md()
                        .bg(p.soft)
                        .px(px(10.0))
                        .py(px(7.0))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if oauth_ready { p.accent } else { p.fg })
                                .child(format!(
                                    "{} OAuth setup: {}",
                                    oauth_provider.label(),
                                    if oauth_ready {
                                        "client configured - ready to sign in"
                                    } else {
                                        "client ID not detected yet"
                                    }
                                )),
                        )
                        .children(
                            oauth_steps
                                .into_iter()
                                .map(|step| div().text_xs().text_color(p.muted).child(step)),
                        ),
                );
                content = content.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .w_full()
                        .child(acc_list)
                        .child(form),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(p.surface)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .px(px(24.0))
                    .h(px(54.0))
                    .flex_none()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.fg)
                            .child("Settings"),
                    )
                    .child(div().text_xs().text_color(p.muted).child(current.label())),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(sidebar)
                    .child(
                        div()
                            .id("settings-pane-scroll")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.overlay_scroll)
                            .child(content),
                    ),
            )
            .into_any_element()
    }
}
