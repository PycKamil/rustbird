// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's mailnews subsystems
// (see docs/ARCHITECTURE.md) (MPL-2.0); see NOTICE.

//! rustbird CLI: profile/account management, mail operations, sync,
//! address book, and the terminal UI. Thunderbird equivalent: the
//! application binary minus Gecko — every command maps to a mailnews
//! subsystem operation (see docs/ARCHITECTURE.md).

mod tui;

use rustbird_app::sync::{CalendarSync, SyncOptions};
use rustbird_app::{accounts, send, AppError};
use rustbird_core::*;
use rustbird_proto::ProtoError;
use rustbird_store::{Store, StoreError};
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Debug)]
enum CliError {
    Usage(String),
    Store(StoreError),
    Proto(ProtoError),
    Io(io::Error),
    Msg(String),
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::Usage(m) => write!(f, "{}", m),
            CliError::Store(e) => write!(f, "{}", e),
            CliError::Proto(e) => write!(f, "{}", e),
            CliError::Io(e) => write!(f, "{}", e),
            CliError::Msg(m) => write!(f, "{}", m),
        }
    }
}
impl From<StoreError> for CliError {
    fn from(e: StoreError) -> Self {
        CliError::Store(e)
    }
}
impl From<ProtoError> for CliError {
    fn from(e: ProtoError) -> Self {
        CliError::Proto(e)
    }
}
impl From<io::Error> for CliError {
    fn from(e: io::Error) -> Self {
        CliError::Io(e)
    }
}
impl From<AppError> for CliError {
    fn from(e: AppError) -> Self {
        match e {
            AppError::Proto(e) => CliError::Proto(e),
            AppError::Store(e) => CliError::Store(e),
            AppError::Io(e) => CliError::Io(e),
            AppError::Locked(m) | AppError::Msg(m) => CliError::Msg(m),
        }
    }
}

type CliResult<T> = Result<T, CliError>;

fn usage_err(s: &str) -> CliError {
    CliError::Usage(s.to_string())
}

/// Tiny flag parser: `--key value`, `--key=value`, `--flag`, positionals.
#[derive(Default)]
struct Args {
    pos: Vec<String>,
    opts: HashMap<String, Vec<String>>,
    flags: Vec<String>,
}

impl Args {
    fn parse(argv: &[String]) -> Args {
        let mut a = Args::default();
        let mut i = 0;
        while i < argv.len() {
            let tok = &argv[i];
            if let Some(long) = tok.strip_prefix("--") {
                if let Some((k, v)) = long.split_once('=') {
                    a.opts.entry(k.to_string()).or_default().push(v.to_string());
                } else if i + 1 < argv.len() && !argv[i + 1].starts_with("--") {
                    a.opts
                        .entry(long.to_string())
                        .or_default()
                        .push(argv[i + 1].clone());
                    i += 1;
                } else {
                    a.flags.push(long.to_string());
                }
            } else {
                a.pos.push(tok.clone());
            }
            i += 1;
        }
        a
    }
    fn opt(&self, k: &str) -> Option<&str> {
        self.opts.get(k).and_then(|v| v.first()).map(|s| s.as_str())
    }
    fn opt_all(&self, k: &str) -> Vec<&str> {
        self.opts
            .get(k)
            .map(|v| v.iter().map(|s| s.as_str()).collect())
            .unwrap_or_default()
    }
    fn has(&self, k: &str) -> bool {
        self.flags.iter().any(|f| f == k) || self.opts.contains_key(k)
    }
    fn need(&self, k: &str) -> CliResult<&str> {
        self.opt(k)
            .ok_or_else(|| usage_err(&format!("missing required --{}", k)))
    }
}

struct Ctx {
    profile_dir: PathBuf,
    store: Store,
    json: bool,
}

impl Ctx {
    fn out(&self, text: &str) {
        if self.json {
            // Callers that opt into JSON print structured data themselves;
            // plain notices go to stderr in JSON mode.
            eprintln!("{}", text);
        } else {
            println!("{}", text);
        }
    }
    fn out_json(&self, v: &serde_json::Value) {
        println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
    }
    fn load_profile(&self) -> Profile {
        Profile::load(&self.profile_dir)
    }
    fn save_profile(&self, p: &Profile) -> CliResult<()> {
        Ok(p.save(&self.profile_dir)?)
    }

    /// Resolve a user-supplied folder name to its stored folder.
    ///
    /// Account mail lives under `<account-prefix>/<folder>`; a bare name
    /// like `Inbox` or `Drafts` resolves to the single account folder that
    /// owns it. Names containing `/` are always taken literally, and a bare
    /// default folder created by `init` is only used when no account folder
    /// matches it.
    fn resolve_folder(&self, name: &str) -> CliResult<String> {
        if name.contains('/') {
            return Ok(name.to_string());
        }
        let special = special_folder(name).is_some();
        let candidates: Vec<String> = self
            .store
            .list_folders()?
            .into_iter()
            .filter(|f| {
                let Some((_, rest)) = f.split_once('/') else {
                    return false;
                };
                if rest.contains('/') {
                    return false;
                }
                if special {
                    rest.eq_ignore_ascii_case(name)
                } else {
                    rest == name
                }
            })
            .collect();
        if candidates.is_empty() {
            return Ok(name.to_string());
        }
        let count = |folder: &str| {
            self.store
                .folder_stats(folder)
                .map(|(total, _)| total)
                .unwrap_or(0)
        };
        let exact_nonempty = self.store.folder_exists(name) && count(name) > 0;
        if exact_nonempty {
            let mut all = vec![name.to_string()];
            all.extend(candidates.iter().filter(|c| count(c) > 0).cloned());
            if all.len() == 1 {
                return Ok(name.to_string());
            }
            return Err(CliError::Msg(format!(
                "folder '{}' is ambiguous; use one of: {}",
                name,
                all.join(", ")
            )));
        }
        if candidates.len() == 1 {
            return Ok(candidates.into_iter().next().unwrap());
        }
        Err(CliError::Msg(format!(
            "folder '{}' exists in multiple accounts: {}; pass the full folder name",
            name,
            candidates.join(", ")
        )))
    }

    /// Destination folder for `mail move`. A bare special folder moves
    /// within the source account's namespace; otherwise resolve normally.
    fn move_target(&self, from: &str, to: &str) -> CliResult<String> {
        if !to.contains('/') && special_folder(to).is_some() && from.contains('/') {
            return Ok(sibling_special_folder(from, to));
        }
        self.resolve_folder(to)
    }

    /// Find (folder, resolved key) for a possibly-prefix id.
    fn locate(&self, id: &str, folder: Option<&str>) -> CliResult<(String, String)> {
        if let Some(f) = folder {
            let folder = self.resolve_folder(f)?;
            let key = self.store.resolve_id(&folder, id)?;
            return Ok((folder, key));
        }
        for f in self.store.list_folders()? {
            if let Ok(k) = self.store.resolve_id(&f, id) {
                return Ok((f, k));
            }
        }
        Err(CliError::Store(StoreError::NotFound(format!(
            "message {} in any folder",
            id
        ))))
    }
}

const HELP: &str = "\
Rustbird — mail client (independent Rust mail engine)

USAGE:
  rustbird [--profile DIR] [--json] <command> [args]

PROFILE / ACCOUNTS
  init                              create profile + default folders
  account add --email E --name N [--id ID]
      [--imap HOST[:PORT] --imap-user U] [--imap-security plain|starttls|tls]
      [--pop3 HOST[:PORT] --pop3-user U]
      [--smtp HOST[:PORT] --smtp-user U] [--smtp-security ...]
      [--password-env VAR]          password read from env VAR, never stored
      [--password-keychain ACCT]    store password in the OS keychain under ACCT
                                    (from --password-env / --password / --password-stdin)
      [--oauth-client-id ID --oauth-client-secret-env VAR]   XOAUTH2 (Gmail); no client
                                    ships with Rustbird — ID/secret come from the env
                                    (GOOGLE_OAUTH_CLIENT_ID / GOOGLE_OAUTH_SECRET, or
                                    <profile>/.env; see .env.example)
      [--oauth-provider google|microsoft]   default: guessed from the host;
                                    Microsoft needs no secret env (public client)
      [--exclude-folder NAME]...    skip remote folder(s) in sync (repeatable;
                                    case-insensitive, trailing * = prefix)
  account oauth [--account ID] [--provider google|microsoft]
      [--client-id ID] [--client-secret-env VAR]
      interactive OAuth sign-in (loopback + PKCE); provider from --provider,
      the account config, or the server host. Client ID from --client-id,
      the account config, or GOOGLE_OAUTH_CLIENT_ID / MICROSOFT_OAUTH_CLIENT_ID
      env/.env (Microsoft: or the ID built into this binary).
      Stores refresh token in <profile>/oauth.json (0600). Then sync/send use XOAUTH2.
  account gmail [--email E] [--name N] [--include-all-mail]
      one-click Gmail: sign in with your own OAuth client (env/.env, see
      above), auto-create the account (Gmail hosts, [Gmail]/All Mail excluded).
  account outlook [--email E] [--name N] [--client-id ID]
      one-click Microsoft 365 / Outlook.com / Hotmail: sign in with Microsoft,
      auto-create the account (outlook.office365.com IMAP/POP3,
      smtp.office365.com:587). Mail only; calendars are not synced.
  account list

FOLDERS
  folder list | create NAME | delete NAME

MAIL
  mail list [--folder F] [--limit N] [--unread]
  mail read ID [--folder F] [--raw]
  mail search QUERY... [--folder F]   (also: from:X subject:X is:unread
                                       has:attachment before:YYYY-MM-DD
                                       tag:NAME, e.g. tag:\"to do\")
  mail flags ID [--seen|--unseen] [--flagged|--unflagged] [--answered]
  mail delete ID [--folder F] [--expunge]
  mail junk ID [--folder F]        (move to Junk + train filter as spam)
  mail not-junk ID [--folder F]    (move to Inbox + train filter as ham)
  mail tag ID TAG... [--folder F]  (add tags by name or keyword; synced to
                                    IMAP as keywords)
  mail untag ID (TAG...|--all) [--folder F]

TAGS (Thunderbird-compatible; defaults: Important, Work, Personal, To Do, Later)
  tag list
  tag add NAME [--color #RRGGBB]
  tag rename TAG NAME | tag color TAG #RRGGBB
  tag delete TAG                    (messages keep the keyword)
  compose --to A [--to B] [--cc C] --subject S (--body T | --body-file F)
          [--html-file F] [--attach PATH]...
          [--account ID] [--draft | --send-later]   (default: send via SMTP)
          [--template NAME] [--reply ID] [--in-reply-to MID] [--references MIDS]
  template list|add --name N [--subject S] (--body T | --body-file F)|delete NAME

FILTERS (rules; run on new Inbox mail at sync, filters before junk)
  filter list
  filter add --name N --if COND [--if COND]... --then ACTION [--then ACTION]...
             [--any] [--account ID]... [--disabled]     (same name replaces)
      COND:   FIELD OP VALUE — FIELD from|to|cc|to-or-cc|subject|body|
              header:NAME|size (KB)|attachment (is/is-not, no value)|
              tag (contains|not-contains|is|is-not TAG)|all
              OP contains|not-contains|is|is-not|begins-with|ends-with|gt|lt
      ACTION: move-to FOLDER|mark-read|mark-unread|flag|tag TAG|junk|delete|stop
      e.g. filter add --name Rust --if \"header:List-Id contains rust-lang\"
                      --then mark-read --then \"move-to Lists/Rust\"
  filter delete|enable|disable NAME
  filter up|down NAME               (rules run top to bottom)
  filter run [--folder F] [--account ID] [--dry-run]   (default folder Inbox;
                                    without --account only unscoped rules run)
  filter import FILE [--account ID]  (Thunderbird msgFilterRules.dat)
  import-mbox FILE [--folder F]
  export-mbox --out FILE [--folder F]

SYNC / ADDRESS BOOK / UI
  sync [--account ID] [--imap|--pop3] [--delete-from-server] [--calendar]
  addressbook list|search Q|add --name N --email E|import FILE|export [FILE]
  tui [--folder F]
  mcp                MCP server for agents (stdio), read-only mail/calendar tools
  mcp --http [--port N]   same server over loopback HTTP (default port 8787)

ENV: RUSTBIRD_HOME (profile dir, default ~/.rustbird); passwords via
--password-env VAR names only.
";

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // Global --profile/--json may appear anywhere; hoist them out.
    let mut profile: Option<String> = None;
    let mut json = false;
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--profile" if i + 1 < argv.len() => {
                profile = Some(argv[i + 1].clone());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--help" | "-h" => {
                print!("{}", HELP);
                return ExitCode::SUCCESS;
            }
            other => {
                rest.push(other.to_string());
                i += 1;
            }
        }
    }
    if rest.is_empty() {
        eprint!("{}", HELP);
        return ExitCode::from(2);
    }
    let profile_dir = resolve_profile_dir(profile.as_deref().map(Path::new));
    let store = Store::new(profile_dir.join("Mail"));
    rustbird_core::secure::encrypt_known_profile_files(&profile_dir);
    rustbird_app::backup::load_profile_env(&profile_dir);
    let ctx = Ctx {
        store,
        profile_dir,
        json,
    };
    match run(&ctx, &rest) {
        Ok(()) => ExitCode::SUCCESS,
        Err(CliError::Usage(m)) => {
            eprintln!("error: {}\n\nRun `rustbird --help` for usage.", m);
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("error: {}", e);
            ExitCode::FAILURE
        }
    }
}

fn run(ctx: &Ctx, argv: &[String]) -> CliResult<()> {
    let cmd = argv[0].as_str();
    let args = Args::parse(&argv[1..]);
    match cmd {
        "init" => {
            ctx.store.init()?;
            ctx.load_profile().save(&ctx.profile_dir)?;
            let _ = AddressBook::load(&ctx.profile_dir).save(&ctx.profile_dir);
            ctx.out(&format!(
                "initialized Rustbird profile at {}",
                ctx.profile_dir.display()
            ));
            Ok(())
        }
        "account" => account_cmd(ctx, &args),
        "folder" => folder_cmd(ctx, &args),
        "mail" => mail_cmd(ctx, &args),
        "compose" => compose_cmd(ctx, &args),
        "template" => template_cmd(ctx, &args),
        "filter" => filter_cmd(ctx, &args),
        "tag" => tag_cmd(ctx, &args),
        "import-mbox" => {
            let file = args
                .pos
                .first()
                .ok_or_else(|| usage_err("import-mbox needs FILE"))?;
            let folder = ctx.resolve_folder(args.opt("folder").unwrap_or(FOLDER_INBOX))?;
            if !ctx.store.folder_exists(&folder) {
                ctx.store.create_folder(&folder)?;
            }
            let data = std::fs::read(file)?;
            let n = ctx.store.import_mbox(&folder, &data)?;
            ctx.out(&format!("imported {} messages into {}", n, folder));
            Ok(())
        }
        "export-mbox" => {
            let folder = ctx.resolve_folder(args.opt("folder").unwrap_or(FOLDER_INBOX))?;
            let out = args.need("out")?;
            let bytes = ctx.store.export_mbox(&folder)?;
            std::fs::write(out, &bytes)?;
            ctx.out(&format!("exported {} to {}", folder, out));
            Ok(())
        }
        "sync" => sync_cmd(ctx, &args),
        "addressbook" => addressbook_cmd(ctx, &args),
        "tui" => {
            ctx.store.init()?;
            let folder = args
                .opt("folder")
                .map(|f| ctx.resolve_folder(f))
                .transpose()?;
            tui::run(&ctx.store, folder.as_deref()).map_err(CliError::Io)
        }
        "mcp" => {
            ctx.store.init()?;
            if args.has("http") {
                let port: u16 = args
                    .opt("port")
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(rustbird_mcp::DEFAULT_HTTP_PORT);
                let server = rustbird_mcp::serve_http(ctx.profile_dir.clone(), port)
                    .map_err(CliError::Io)?;
                eprintln!("rustbird MCP server listening on {}", server.url());
                loop {
                    std::thread::park();
                }
            } else {
                rustbird_mcp::serve_stdio(ctx.profile_dir.clone()).map_err(CliError::Io)
            }
        }
        other => Err(usage_err(&format!("unknown command '{}'", other))),
    }
}

// ---------------------------------------------------------------- accounts

fn parse_endpoint(s: &str, default_port: u16) -> (String, u16) {
    match s.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty() => {
            (host.to_string(), port.parse().unwrap_or(default_port))
        }
        _ => (s.to_string(), default_port),
    }
}

fn security_of(args: &Args, prefix: &str, default: Security) -> CliResult<Security> {
    match args.opt(&format!("{}-security", prefix)) {
        Some(s) => Security::parse(s)
            .ok_or_else(|| usage_err(&format!("bad --{}-security '{}'", prefix, s))),
        None => Ok(default),
    }
}

fn server_cfg(
    args: &Args,
    prefix: &str,
    default_port: u16,
    default_sec: Security,
) -> CliResult<Option<ServerConfig>> {
    let Some(hostport) = args.opt(prefix) else {
        return Ok(None);
    };
    let (host, port) = parse_endpoint(hostport, default_port);
    let username = args
        .opt(&format!("{}-user", prefix))
        .unwrap_or("")
        .to_string();
    Ok(Some(ServerConfig {
        host,
        port,
        security: security_of(args, prefix, default_sec)?,
        username,
        password_env: args.opt("password-env").map(|s| s.to_string()),
        password_keychain: args.opt("password-keychain").map(|s| s.to_string()),
        oauth: None,
    }))
}

fn account_cmd(ctx: &Ctx, args: &Args) -> CliResult<()> {
    let sub = args.pos.first().map(|s| s.as_str()).unwrap_or("");
    match sub {
        "add" => {
            let email = args.need("email")?.to_string();
            let name = args.opt("name").unwrap_or("").to_string();
            let id = args
                .opt("id")
                .map(|s| s.to_string())
                .unwrap_or_else(|| email.split('@').next().unwrap_or("account").to_string());
            let mut imap = server_cfg(args, "imap", 993, Security::Tls)?;
            let mut pop3 = server_cfg(args, "pop3", 995, Security::Tls)?;
            let mut smtp = server_cfg(args, "smtp", 587, Security::StartTls)?;
            if imap.is_none() && pop3.is_none() && smtp.is_none() {
                return Err(usage_err(
                    "account needs at least one of --imap/--pop3/--smtp",
                ));
            }
            // OAuth2 (e.g. Gmail): --oauth-client-id + --oauth-client-secret-env
            // apply to every server of this account.
            if args.has("oauth-builtin") {
                return Err(usage_err("--oauth-builtin no longer exists: Rustbird ships no OAuth client. Use --oauth-client-id ID --oauth-client-secret-env VAR with your own Google Desktop OAuth client (env / <profile>/.env; see .env.example)"));
            }
            if let Some(cid) = args.opt("oauth-client-id") {
                let provider = match args.opt("oauth-provider") {
                    Some(v) => OAuthProvider::parse(v)
                        .ok_or_else(|| usage_err("--oauth-provider must be google or microsoft"))?,
                    None => OAuthProvider::for_host(
                        [&imap, &pop3, &smtp]
                            .into_iter()
                            .flatten()
                            .next()
                            .map(|c| c.host.as_str())
                            .unwrap_or(""),
                    ),
                };
                // Microsoft desktop clients are public: no secret.
                let secret_env = match (args.opt("oauth-client-secret-env"), provider) {
                    (Some(v), _) => v.to_string(),
                    (None, OAuthProvider::Microsoft) => String::new(),
                    (None, OAuthProvider::Google) => {
                        return Err(usage_err(
                            "--oauth-client-id needs --oauth-client-secret-env VAR",
                        ))
                    }
                };
                let oauth = OAuthConfig {
                    provider,
                    client_id: cid.to_string(),
                    client_secret_env: secret_env,
                };
                for c in [&mut imap, &mut pop3, &mut smtp].into_iter().flatten() {
                    c.oauth = Some(oauth.clone());
                }
            }
            let mut exclude_folders: Vec<String> = Vec::new();
            for v in args.opt_all("exclude-folder") {
                for part in v.split(',') {
                    let p = part.trim().to_string();
                    if !p.is_empty() {
                        exclude_folders.push(p);
                    }
                }
            }
            if let Some(label) = args
                .opt("password-keychain")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                let password = if let Some(v) = args.opt("password") {
                    v.to_string()
                } else if args.has("password-stdin") {
                    let mut line = String::new();
                    io::stdin().read_line(&mut line)?;
                    line.trim_end_matches(['\r', '\n']).to_string()
                } else if let Some(var) = args.opt("password-env") {
                    std::env::var(var)
                        .map_err(|_| CliError::Msg(format!("env var {} not set", var)))?
                } else {
                    return Err(usage_err("--password-keychain ACCT needs a password source: --password-env VAR, --password VALUE, or --password-stdin"));
                };
                keychain_set(&label, &password).map_err(|e| {
                    CliError::Msg(format!("keychain store failed for '{}': {}", label, e))
                })?;
            }
            let mut p = ctx.load_profile();
            let acc = Account {
                id: id.clone(),
                name,
                email,
                imap,
                pop3,
                smtp,
                signature: args.opt("signature").map(|s| s.to_string()),
                sync_exclude_folders: exclude_folders,
                folder_prefix: None,
            };
            let id = p.upsert_account(acc);
            ctx.save_profile(&p)?;
            ctx.out(&format!("account {} saved (profile/accounts.json; passwords referenced by env/keychain only)", id));
            Ok(())
        }
        "oauth" => {
            // Interactive OAuth sign-in (loopback): prints the consent URL,
            // opens the browser, exchanges the returned code, and stores the
            let mut p = ctx.load_profile();
            let idx = match args.opt("account") {
                Some(id) => p
                    .accounts
                    .iter()
                    .position(|a| a.id == id || a.email.eq_ignore_ascii_case(id))
                    .ok_or_else(|| usage_err(&format!("no such account '{}'", id)))?,
                None => 0,
            };
            let acc = p
                .accounts
                .get(idx)
                .ok_or_else(|| usage_err("no accounts configured"))?
                .clone();
            let existing_oauth = acc
                .imap
                .as_ref()
                .and_then(|c| c.oauth.clone())
                .or_else(|| acc.pop3.as_ref().and_then(|c| c.oauth.clone()))
                .or_else(|| acc.smtp.as_ref().and_then(|c| c.oauth.clone()));
            let provider = match args.opt("provider") {
                Some(v) => OAuthProvider::parse(v)
                    .ok_or_else(|| usage_err("--provider must be google or microsoft"))?,
                None => existing_oauth
                    .as_ref()
                    .map(|o| o.provider)
                    .unwrap_or_else(|| {
                        OAuthProvider::for_host(
                            [&acc.imap, &acc.smtp, &acc.pop3]
                                .into_iter()
                                .flatten()
                                .next()
                                .map(|c| c.host.as_str())
                                .unwrap_or(""),
                        )
                    }),
            };
            let existing_oauth = existing_oauth.filter(|o| o.provider == provider);
            let oauth_cfg = accounts::resolve_oauth_config(
                &ctx.profile_dir,
                provider,
                args.opt("client-id")
                    .map(str::to_string)
                    .or_else(|| existing_oauth.as_ref().map(|o| o.client_id.clone())),
                args.opt("client-secret-env")
                    .map(str::to_string)
                    .or_else(|| existing_oauth.as_ref().map(|o| o.client_secret_env.clone())),
            )?;
            let mut probe = acc
                .imap
                .clone()
                .or_else(|| acc.smtp.clone())
                .or_else(|| acc.pop3.clone())
                .ok_or_else(|| usage_err("account has no servers configured"))?;
            probe.oauth = Some(oauth_cfg.clone());
            let secret = rustbird_proto::oauth::resolve_client_secret(&probe, &ctx.profile_dir)
                .map_err(CliError::Proto)?;
            println!(
                "Opening browser for {} sign-in... (if it does not open, use the URL below)",
                provider.label()
            );
            let outcome = rustbird_proto::oauth::run_loopback_oauth(
                provider,
                &oauth_cfg.client_id,
                secret.as_deref(),
                Some(&acc.email),
                |url| println!("Sign-in URL: {}", url),
            )
            .map_err(CliError::Msg)?;
            let acc_mut = &mut p.accounts[idx];
            for c in [&mut acc_mut.imap, &mut acc_mut.pop3, &mut acc_mut.smtp]
                .into_iter()
                .flatten()
            {
                c.oauth = Some(oauth_cfg.clone());
            }
            let saved_for = accounts::store_tokens(
                &ctx.profile_dir,
                [&acc_mut.imap, &acc_mut.pop3, &acc_mut.smtp]
                    .into_iter()
                    .flatten(),
                &outcome,
            )?;
            if saved_for.is_empty() {
                return Err(CliError::Msg("account has no servers configured".into()));
            }
            ctx.save_profile(&p)?;
            ctx.out(&format!(
                "{} sign-in complete for {} (tokens stored for {})",
                provider.label(),
                acc.email,
                saved_for.join(", ")
            ));
            Ok(())
        }
        "gmail" | "outlook" | "microsoft" => {
            // One-click account: browser sign-in, then create/update the
            // account from the signed-in email (ID token) with the
            // provider's hosts.
            let provider = if sub == "gmail" {
                OAuthProvider::Google
            } else {
                OAuthProvider::Microsoft
            };
            let setup = accounts::OAuthSetup {
                provider,
                client_id: args.opt("client-id").map(str::to_string),
                client_secret_env: args.opt("client-secret-env").map(str::to_string),
                email_fallback: args.opt("email").map(str::to_string),
                name: args.opt("name").map(str::to_string),
                include_all_mail: args.has("include-all-mail"),
            };
            let signin = accounts::prepare_oauth_account(&ctx.profile_dir, setup)?;
            println!("Opening browser to sign in with {}...", provider.label());
            let acc = signin.run(|url| println!("Sign-in URL: {}", url))?;
            let kind = match provider {
                OAuthProvider::Google => "Gmail",
                OAuthProvider::Microsoft => "Microsoft",
            };
            ctx.out(&format!(
                "{} account {} ready (IMAP/SMTP via XOAUTH2). Run: rustbird sync --imap",
                kind, acc.email
            ));
            Ok(())
        }
        "list" | "" => {
            let p = ctx.load_profile();
            if ctx.json {
                ctx.out_json(&serde_json::to_value(&p.accounts).unwrap());
            } else if p.accounts.is_empty() {
                ctx.out("no accounts configured (rustbird account add ...)");
            } else {
                for a in &p.accounts {
                    let srv = |c: &Option<ServerConfig>| match c {
                        Some(c) => {
                            let mut s = format!("{}:{}", c.host, c.port);
                            if !c.username.is_empty() {
                                s.push_str(&format!(" user={}", c.username));
                            }
                            s.push_str(&format!(" ({})", c.security.as_str()));
                            s
                        }
                        None => "-".to_string(),
                    };
                    ctx.out(&format!(
                        "{} <{}>  id={}\n  imap: {}\n  pop3: {}\n  smtp: {}",
                        a.name,
                        a.email,
                        a.id,
                        srv(&a.imap),
                        srv(&a.pop3),
                        srv(&a.smtp)
                    ));
                }
            }
            Ok(())
        }
        other => Err(usage_err(&format!(
            "unknown account subcommand '{}'",
            other
        ))),
    }
}

// ---------------------------------------------------------------- folders

fn folder_cmd(ctx: &Ctx, args: &Args) -> CliResult<()> {
    let sub = args.pos.first().map(|s| s.as_str()).unwrap_or("");
    match sub {
        "list" | "" => {
            let folders = ctx.store.list_folders()?;
            if ctx.json {
                let v: Vec<_> = folders
                    .iter()
                    .map(|f| {
                        let (total, unread) = ctx.store.folder_stats(f).unwrap_or((0, 0));
                        serde_json::json!({"name": f, "unread": unread, "total": total})
                    })
                    .collect();
                ctx.out_json(&serde_json::json!(v));
            } else {
                for f in &folders {
                    let (total, unread) = ctx.store.folder_stats(f).unwrap_or((0, 0));
                    ctx.out(&format!(
                        "{}{} ({} unread, {} total)",
                        f,
                        if unread > 0 { "*" } else { "" },
                        unread,
                        total
                    ));
                }
            }
            Ok(())
        }
        "create" => {
            let name = args
                .pos
                .get(1)
                .ok_or_else(|| usage_err("folder create needs NAME"))?;
            ctx.store.create_folder(name)?;
            ctx.store.record_folder_create(name);
            ctx.out(&format!("created folder {}", name));
            Ok(())
        }
        "delete" => {
            let name = args
                .pos
                .get(1)
                .ok_or_else(|| usage_err("folder delete needs NAME"))?;
            let name = ctx.resolve_folder(name)?;
            ctx.store.delete_folder(&name)?;
            ctx.out(&format!("deleted folder {}", name));
            Ok(())
        }
        other => Err(usage_err(&format!("unknown folder subcommand '{}'", other))),
    }
}

// ---------------------------------------------------------------- mail

fn date_label(ts: Option<i64>) -> String {
    match ts.map(|t| {
        let days = t.div_euclid(86400);
        civil_from_days(days)
    }) {
        Some((y, m, d)) => format!("{:04}-{:02}-{:02}", y, m, d),
        None => "????-??-??".into(),
    }
}

fn print_metas(ctx: &Ctx, metas: &[MessageMeta]) {
    if ctx.json {
        ctx.out_json(&serde_json::to_value(metas).unwrap());
        return;
    }
    if metas.is_empty() {
        println!("(no messages)");
        return;
    }
    let tags = TagSet::load(&ctx.profile_dir);
    for m in metas {
        let flags = m.flags.to_maildir();
        let att = if m.has_attachments { "@" } else { " " };
        println!(
            "{} {} {} {:<28} {}{} {}",
            m.id,
            if m.is_unread() { "*" } else { " " },
            att,
            date_label(m.date.or(m.internal_date)),
            flags,
            m.folder,
            truncate(&m.from, 24)
        );
        if m.tags.is_empty() {
            println!("            {}", truncate(&m.subject, 72));
        } else {
            println!(
                "            {}  [{}]",
                truncate(&m.subject, 64),
                tag_names(&tags, &m.tags)
            );
        }
    }
}

fn tag_names(defs: &TagSet, keys: &[String]) -> String {
    keys.iter()
        .map(|k| defs.display_name(k).to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Resolve a user-typed tag (name or keyword) to its keyword.
fn resolve_tag(defs: &TagSet, s: &str) -> CliResult<String> {
    let k = defs.resolve(s.trim());
    if !tags::is_valid_keyword(&k) {
        return Err(usage_err(&format!("'{}' is not a valid tag", s)));
    }
    Ok(k)
}

fn tag_cmd(ctx: &Ctx, args: &Args) -> CliResult<()> {
    let sub = args.pos.first().map(|s| s.as_str()).unwrap_or("list");
    let mut defs = TagSet::load(&ctx.profile_dir);
    let arg = |i: usize, what: &str| -> CliResult<String> {
        args.pos
            .get(i)
            .cloned()
            .ok_or_else(|| usage_err(&format!("tag {} needs {}", sub, what)))
    };
    let find = |defs: &TagSet, s: &str| -> CliResult<String> {
        let k = defs.resolve(s);
        defs.get(&k)
            .map(|t| t.key.clone())
            .ok_or_else(|| usage_err(&format!("no tag named '{}'", s)))
    };
    match sub {
        "list" => {
            if ctx.json {
                ctx.out_json(&serde_json::to_value(&defs.tags).unwrap());
            } else {
                for t in &defs.tags {
                    ctx.out(&format!("{}\t{}\t{}", t.key, t.color, t.name));
                }
            }
            return Ok(());
        }
        "add" => {
            let name = args.pos[1..].join(" ");
            let color = args.opt("color").unwrap_or(tags::UNDEFINED_TAG_COLOR);
            if tags::normalize_color(color).is_none() {
                return Err(usage_err("--color takes #RRGGBB"));
            }
            let key = defs.add(&name, color).map_err(|e| usage_err(&e))?;
            ctx.out(&format!("tag {} ({})", name.trim(), key));
        }
        "rename" => {
            let key = find(&defs, &arg(1, "TAG NAME")?)?;
            let name = args.pos[2..].join(" ");
            if name.trim().is_empty() {
                return Err(usage_err("tag rename needs TAG NAME"));
            }
            if let Some(t) = defs.tags.iter_mut().find(|t| t.key == key) {
                t.name = name.trim().to_string();
            }
            ctx.out(&format!("renamed {} to {}", key, name.trim()));
        }
        "color" => {
            let key = find(&defs, &arg(1, "TAG #RRGGBB")?)?;
            let color = tags::normalize_color(&arg(2, "TAG #RRGGBB")?)
                .ok_or_else(|| usage_err("color takes #RRGGBB"))?;
            if let Some(t) = defs.tags.iter_mut().find(|t| t.key == key) {
                t.color = color.clone();
            }
            ctx.out(&format!("{} color {}", key, color));
        }
        "delete" => {
            let key = find(&defs, &args.pos[1..].join(" "))?;
            defs.remove(&key);
            ctx.out(&format!("deleted tag {} (messages keep the keyword)", key));
        }
        other => {
            return Err(usage_err(&format!(
                "unknown tag subcommand '{}' (list|add|rename|color|delete)",
                other
            )))
        }
    }
    defs.save(&ctx.profile_dir)?;
    Ok(())
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn mail_cmd(ctx: &Ctx, args: &Args) -> CliResult<()> {
    let sub = args.pos.first().map(|s| s.as_str()).unwrap_or("");
    match sub {
        "list" => {
            let folder = match args.opt("folder") {
                Some(f) => ctx.resolve_folder(f)?,
                None => ctx.resolve_folder(FOLDER_INBOX)?,
            };
            let limit: usize = args.opt("limit").and_then(|s| s.parse().ok()).unwrap_or(50);
            let mut metas: Vec<MessageMeta> =
                ctx.store.list_messages(&folder).unwrap_or_default();
            if args.has("unread") {
                metas.retain(|m| m.is_unread());
            }
            metas.truncate(limit);
            print_metas(ctx, &metas);
            Ok(())
        }
        "search" => {
            let qtext = args.pos[1..].join(" ");
            if qtext.trim().is_empty() {
                return Err(usage_err("search needs a query"));
            }
            let q = SearchQuery::parse(&qtext).resolve_tags(&TagSet::load(&ctx.profile_dir));
            let metas = match args.opt("folder") {
                Some(f) => {
                    let folder = ctx.resolve_folder(f)?;
                    ctx.store.search_folder(&folder, &q)?
                }
                None => ctx.store.search_all(&q)?,
            };
            print_metas(ctx, &metas);
            Ok(())
        }
        "read" => {
            let id = args.pos.get(1).ok_or_else(|| usage_err("read needs ID"))?;
            let (folder, key) = ctx.locate(id, args.opt("folder"))?;
            if args.has("raw") {
                let raw = ctx.store.read_raw(&folder, &key)?;
                io::stdout().write_all(&raw)?;
                return Ok(());
            }
            let m = ctx.store.read_message(&folder, &key)?;
            if ctx.json {
                ctx.out_json(&serde_json::to_value(&m).unwrap());
                return Ok(());
            }
            println!("Id:      {}", m.id);
            println!("Folder:  {}", m.folder);
            println!("From:    {}", format_addresses(&m.from));
            println!("To:      {}", format_addresses(&m.to));
            if !m.cc.is_empty() {
                println!("Cc:      {}", format_addresses(&m.cc));
            }
            println!("Subject: {}", m.subject);
            println!(
                "Date:    {}",
                m.date.map(rustbird_mime::format_date).unwrap_or_default()
            );
            println!("Flags:   {}", m.flags.to_maildir());
            if !m.tags.is_empty() {
                println!(
                    "Tags:    {}",
                    tag_names(&TagSet::load(&ctx.profile_dir), &m.tags)
                );
            }
            if !m.attachments.is_empty() {
                println!("Attachments:");
                for a in &m.attachments {
                    println!(
                        "  {} ({}, {} bytes)",
                        a.filename.as_deref().unwrap_or("(unnamed)"),
                        a.content_type,
                        a.size()
                    );
                }
            }
            println!();
            println!("{}", m.text_body);
            if let Some(h) = &m.html_body {
                println!("\n--- HTML ---\n{}", h);
            }
            Ok(())
        }
        "flags" => {
            let id = args.pos.get(1).ok_or_else(|| usage_err("flags needs ID"))?;
            let (folder, key) = ctx.locate(id, args.opt("folder"))?;
            let mut flags = ctx.store.read_message(&folder, &key)?.flags;
            if args.has("seen") {
                flags.insert(Flags::SEEN);
            }
            if args.has("unseen") {
                flags.remove(Flags::SEEN);
            }
            if args.has("flagged") {
                flags.insert(Flags::FLAGGED);
            }
            if args.has("unflagged") {
                flags.remove(Flags::FLAGGED);
            }
            if args.has("answered") {
                flags.insert(Flags::ANSWERED);
            }
            if args.has("deleted") {
                flags.insert(Flags::DELETED);
            }
            if args.has("draft") {
                flags.insert(Flags::DRAFT);
            }
            ctx.store.set_flags(&folder, &key, flags)?;
            ctx.out(&format!("{} flags={}", key, flags.to_maildir()));
            Ok(())
        }
        "delete" => {
            let id = args
                .pos
                .get(1)
                .ok_or_else(|| usage_err("delete needs ID"))?;
            let (folder, key) = ctx.locate(id, args.opt("folder"))?;
            if args.has("expunge") {
                ctx.store.expunge_message(&folder, &key)?;
                ctx.out(&format!("expunged {}", key));
            } else {
                ctx.store.delete_message(&folder, &key)?;
                ctx.out(&format!("moved {} to Trash", key));
            }
            Ok(())
        }
        "move" => {
            let id = args.pos.get(1).ok_or_else(|| usage_err("move needs ID"))?;
            let to_raw = args.need("to")?.to_string();
            let (folder, key) = ctx.locate(id, args.opt("folder"))?;
            let to = ctx.move_target(&folder, &to_raw)?;
            if !ctx.store.folder_exists(&to) {
                ctx.store.create_folder(&to)?;
            }
            ctx.store.move_message(&folder, &key, &to)?;
            ctx.out(&format!("moved {} {} -> {}", key, folder, to));
            Ok(())
        }
        "junk" => {
            let id = args.pos.get(1).ok_or_else(|| usage_err("junk needs ID"))?;
            let (folder, key) = ctx.locate(id, args.opt("folder"))?;
            let (ham, spam) = ctx.store.mark_junk(&ctx.profile_dir, &folder, &key)?;
            ctx.out(&format!(
                "{} -> Junk (training: {} ham / {} spam)",
                key, ham, spam
            ));
            Ok(())
        }
        "not-junk" => {
            let id = args
                .pos
                .get(1)
                .ok_or_else(|| usage_err("not-junk needs ID"))?;
            let (folder, key) = ctx.locate(id, args.opt("folder"))?;
            let (ham, spam) = ctx.store.mark_not_junk(&ctx.profile_dir, &folder, &key)?;
            ctx.out(&format!(
                "{} -> Inbox (training: {} ham / {} spam)",
                key, ham, spam
            ));
            Ok(())
        }
        "tag" | "untag" => {
            let id = args
                .pos
                .get(1)
                .ok_or_else(|| usage_err(&format!("{} needs ID", sub)))?;
            let (_folder, key) = ctx.locate(id, args.opt("folder"))?;
            let defs = TagSet::load(&ctx.profile_dir);
            let wanted = args.pos[2..]
                .iter()
                .map(|t| resolve_tag(&defs, t))
                .collect::<CliResult<Vec<_>>>()?;
            let now = if sub == "tag" {
                if wanted.is_empty() {
                    return Err(usage_err("tag needs ID TAG..."));
                }
                ctx.store.add_tags(&key, &wanted)?
            } else if args.has("all") {
                ctx.store.set_tags::<&str>(&key, &[])?
            } else {
                if wanted.is_empty() {
                    return Err(usage_err("untag needs ID TAG... or --all"));
                }
                let mut cur = ctx.store.tags_of(&key);
                cur.retain(|t| !wanted.iter().any(|w| w.eq_ignore_ascii_case(t)));
                ctx.store.set_tags(&key, &cur)?
            };
            if ctx.json {
                ctx.out_json(&serde_json::json!({ "id": key, "tags": now }));
            } else {
                ctx.out(&format!("{} tags=[{}]", key, tag_names(&defs, &now)));
            }
            Ok(())
        }
        other => Err(usage_err(&format!(
            "unknown mail subcommand '{}' (list|read|search|flags|tag|untag|delete|move|junk|not-junk)",
            other
        ))),
    }
}

// ---------------------------------------------------------------- compose / send

fn template_cmd(ctx: &Ctx, args: &Args) -> CliResult<()> {
    let sub = args.pos.first().map(|s| s.as_str()).unwrap_or("");
    let mut templates = load_templates(&ctx.profile_dir);
    match sub {
        "list" | "" => {
            if ctx.json {
                ctx.out_json(&serde_json::to_value(&templates).unwrap());
            } else if templates.is_empty() {
                ctx.out("(no templates)");
            } else {
                for t in &templates {
                    ctx.out(&format!("{}\t{}", t.name, t.subject));
                }
            }
            Ok(())
        }
        "add" => {
            let name = args.need("name")?.to_string();
            let body = if let Some(f) = args.opt("body-file") {
                std::fs::read_to_string(f)?
            } else {
                args.opt("body").unwrap_or("").to_string()
            };
            let t = Template {
                name: name.clone(),
                subject: args.opt("subject").unwrap_or("").to_string(),
                body,
            };
            match templates.iter_mut().find(|x| x.name == name) {
                Some(slot) => *slot = t,
                None => templates.push(t),
            }
            save_templates(&ctx.profile_dir, &templates)?;
            ctx.out(&format!("saved template {}", name));
            Ok(())
        }
        "delete" => {
            let name = args
                .pos
                .get(1)
                .ok_or_else(|| usage_err("delete needs NAME"))?;
            let before = templates.len();
            templates.retain(|t| &t.name != name);
            if templates.len() == before {
                return Err(CliError::Msg(format!("no template '{}'", name)));
            }
            save_templates(&ctx.profile_dir, &templates)?;
            ctx.out(&format!("deleted template {}", name));
            Ok(())
        }
        other => Err(usage_err(&format!(
            "unknown template subcommand '{}' (list|add|delete)",
            other
        ))),
    }
}

// ---------------------------------------------------------------- filters

fn filter_cmd(ctx: &Ctx, args: &Args) -> CliResult<()> {
    use rustbird_core::filters::*;
    let sub = args.pos.first().map(|s| s.as_str()).unwrap_or("");
    let mut rules = load_filters(&ctx.profile_dir);
    let name_arg = || {
        args.pos
            .get(1)
            .map(|s| s.as_str())
            .ok_or_else(|| usage_err(&format!("filter {} needs NAME", sub)))
    };
    let find = |rules: &[FilterRule], name: &str| {
        rules
            .iter()
            .position(|r| r.name == name)
            .ok_or_else(|| CliError::Msg(format!("no filter '{}'", name)))
    };
    // Exact id/email match (Profile::account falls back to the first
    // account, which would silently scope a rule to the wrong one).
    let resolve_account = |s: &str| -> CliResult<String> {
        ctx.load_profile()
            .accounts
            .iter()
            .find(|a| a.id == s || a.email.eq_ignore_ascii_case(s))
            .map(|a| a.id.clone())
            .ok_or_else(|| CliError::Msg(format!("no account '{}'", s)))
    };
    match sub {
        "list" | "" => {
            if ctx.json {
                ctx.out_json(&serde_json::to_value(&rules).unwrap());
            } else if rules.is_empty() {
                ctx.out("(no filters)");
            } else {
                for (i, r) in rules.iter().enumerate() {
                    let scope = if r.accounts.is_empty() {
                        String::new()
                    } else {
                        format!("  [accounts: {}]", r.accounts.join(", "))
                    };
                    ctx.out(&format!(
                        "{}. {}{}{}",
                        i + 1,
                        r.name,
                        if r.enabled { "" } else { "  (disabled)" },
                        scope
                    ));
                    let joiner = if r.match_any {
                        "\n      or "
                    } else {
                        "\n      and "
                    };
                    let conds: Vec<String> = r.conditions.iter().map(|c| c.to_string()).collect();
                    let acts: Vec<String> = r.actions.iter().map(|a| a.to_string()).collect();
                    ctx.out(&format!("   if   {}", conds.join(joiner)));
                    ctx.out(&format!("   then {}", acts.join(", ")));
                }
            }
            Ok(())
        }
        "add" => {
            let name = args.need("name")?.to_string();
            // Tags may be given by display name ("tag is To Do"); rules
            // store keywords, like Thunderbird.
            let defs = TagSet::load(&ctx.profile_dir);
            let mut conditions = args
                .opt_all("if")
                .iter()
                .map(|c| parse_condition(c))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| usage_err(&e))?;
            for c in &mut conditions {
                if c.field == rustbird_core::filters::FilterField::Tag {
                    c.value = resolve_tag(&defs, &c.value)?;
                }
            }
            let actions = args
                .opt_all("then")
                .iter()
                .map(|a| match a.trim().split_once(char::is_whitespace) {
                    Some((verb, rest)) if verb.eq_ignore_ascii_case("tag") => {
                        Ok(rustbird_core::filters::FilterAction::AddTag(
                            resolve_tag(&defs, rest.trim().trim_matches('"'))
                                .map_err(|e| e.to_string())?,
                        ))
                    }
                    _ => parse_action(a),
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| usage_err(&e))?;
            if conditions.is_empty() || actions.is_empty() {
                return Err(usage_err(
                    "filter add needs at least one --if and one --then",
                ));
            }
            let accounts = args
                .opt_all("account")
                .into_iter()
                .map(resolve_account)
                .collect::<CliResult<Vec<_>>>()?;
            let rule = FilterRule {
                name: name.clone(),
                enabled: !args.has("disabled"),
                accounts,
                match_any: args.has("any"),
                conditions,
                actions,
            };
            match rules.iter_mut().find(|r| r.name == name) {
                Some(slot) => *slot = rule,
                None => rules.push(rule),
            }
            save_filters(&ctx.profile_dir, &rules)?;
            ctx.out(&format!("saved filter {}", name));
            Ok(())
        }
        "delete" | "enable" | "disable" | "up" | "down" => {
            let name = name_arg()?;
            let i = find(&rules, name)?;
            match sub {
                "delete" => {
                    rules.remove(i);
                }
                "enable" => rules[i].enabled = true,
                "disable" => rules[i].enabled = false,
                "up" if i > 0 => rules.swap(i, i - 1),
                "down" if i + 1 < rules.len() => rules.swap(i, i + 1),
                _ => {}
            }
            save_filters(&ctx.profile_dir, &rules)?;
            ctx.out(&format!("{} filter {}", sub, name));
            Ok(())
        }
        "run" => {
            let folder = args.opt("folder").unwrap_or(FOLDER_INBOX);
            let account = args.opt("account").map(resolve_account).transpose()?;
            let account = account.as_deref();
            let dry = args.has("dry-run");
            let hits = ctx
                .store
                .run_filters_on_folder(&rules, account, folder, dry)?;
            if ctx.json {
                let v: Vec<_> = hits
                    .iter()
                    .map(|(id, subject, plan, dest)| {
                        serde_json::json!({
                            "id": id,
                            "subject": subject,
                            "rules": plan.matched,
                            "folder": dest,
                        })
                    })
                    .collect();
                ctx.out_json(&serde_json::Value::Array(v));
            } else {
                for (id, subject, plan, dest) in &hits {
                    let short: String = id.chars().take(12).collect();
                    let to = if dest.eq_ignore_ascii_case(folder) {
                        String::new()
                    } else {
                        format!(" -> {}", dest)
                    };
                    ctx.out(&format!(
                        "{}  {}  [{}]{}",
                        short,
                        subject,
                        plan.matched.join(", "),
                        to
                    ));
                }
                ctx.out(&format!(
                    "{} {} message(s) in {}",
                    if dry { "would filter" } else { "filtered" },
                    hits.len(),
                    folder
                ));
            }
            Ok(())
        }
        "import" => {
            let file = name_arg()?;
            let account = args.opt("account").map(resolve_account).transpose()?;
            let account = account.as_deref();
            let text = String::from_utf8_lossy(&std::fs::read(file)?).into_owned();
            let imp = import_thunderbird(&text, account);
            for w in &imp.warnings {
                eprintln!("warning: {}", w);
            }
            let n = imp.rules.len();
            for r in imp.rules {
                match rules.iter_mut().find(|x| x.name == r.name) {
                    Some(slot) => *slot = r,
                    None => rules.push(r),
                }
            }
            save_filters(&ctx.profile_dir, &rules)?;
            ctx.out(&format!("imported {} filter(s) from {}", n, file));
            Ok(())
        }
        other => Err(usage_err(&format!(
            "unknown filter subcommand '{}' (list|add|delete|enable|disable|up|down|run|import)",
            other
        ))),
    }
}

fn compose_cmd(ctx: &Ctx, args: &Args) -> CliResult<()> {
    let profile = ctx.load_profile();
    let account: &Account = match args.opt("account") {
        Some(id) => profile
            .account(id)
            .ok_or_else(|| usage_err(&format!("no such account '{}'", id)))?,
        None => profile
            .accounts
            .first()
            .ok_or_else(|| usage_err("no account configured; run `rustbird account add ...`"))?,
    };
    let mut to: Vec<MailAddress> = Vec::new();
    for t in args.opt_all("to") {
        to.extend(rustbird_mime::parse_address_list(t));
    }
    if let Some(t) = args.opt("to-file") {
        let txt = std::fs::read_to_string(t)?;
        for line in txt.lines() {
            if !line.trim().is_empty() {
                to.extend(rustbird_mime::parse_address_list(line));
            }
        }
    }
    let mut cc: Vec<MailAddress> = Vec::new();
    for t in args.opt_all("cc") {
        cc.extend(rustbird_mime::parse_address_list(t));
    }
    let mut bcc: Vec<MailAddress> = Vec::new();
    for t in args.opt_all("bcc") {
        bcc.extend(rustbird_mime::parse_address_list(t));
    }
    let template = args
        .opt("template")
        .map(|name| {
            load_templates(&ctx.profile_dir)
                .into_iter()
                .find(|t| t.name == name)
                .ok_or_else(|| usage_err(&format!("no template '{}'", name)))
        })
        .transpose()?;
    let reply_msg: Option<Message> = match args.opt("reply") {
        Some(id) => {
            let (folder, key) = ctx.locate(id, args.opt("folder"))?;
            Some(ctx.store.read_message(&folder, &key)?)
        }
        None => None,
    };
    if to.is_empty() {
        if let Some(m) = &reply_msg {
            to = m.from.clone();
        }
    }
    if to.is_empty() {
        return Err(usage_err("compose needs at least one --to (or --reply ID)"));
    }

    let subject = args
        .opt("subject")
        .map(|s| s.to_string())
        .or_else(|| {
            template
                .as_ref()
                .map(|t| t.subject.clone())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            reply_msg.as_ref().map(|m| {
                if m.subject.to_ascii_lowercase().starts_with("re:") {
                    m.subject.clone()
                } else {
                    format!("Re: {}", m.subject)
                }
            })
        })
        .unwrap_or_default();
    let text_body = if let Some(f) = args.opt("body-file") {
        std::fs::read_to_string(f)?
    } else if let Some(b) = args.opt("body") {
        b.to_string()
    } else if let Some(t) = &template {
        t.body.clone()
    } else if let Some(m) = &reply_msg {
        let mut q = format!(
            "\n\nOn {} {} wrote:\n",
            m.date.map(rustbird_mime::format_date).unwrap_or_default(),
            format_addresses(&m.from)
        );
        for line in m.text_body.lines() {
            q.push_str("> ");
            q.push_str(line);
            q.push('\n');
        }
        q
    } else {
        String::new()
    };
    let html_body = args
        .opt("html-file")
        .map(std::fs::read_to_string)
        .transpose()?;
    let mut attachments = Vec::new();
    for p in args.opt_all("attach") {
        let data = std::fs::read(p)?;
        let fname = Path::new(p)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned());
        let ctype = "application/octet-stream";
        attachments.push(Attachment {
            filename: fname,
            content_type: ctype.into(),
            data,
            content_id: None,
            decoded_size: None,
            part_index: None,
        });
    }
    let mut in_reply_to = args.opt("in-reply-to").map(|s| s.to_string());
    let mut references: Vec<String> = Vec::new();
    for r in args.opt_all("references") {
        for tok in r.split(|c: char| c.is_whitespace() || c == ',') {
            let id = tok.trim_matches(['<', '>']).to_string();
            if !id.is_empty() && !references.contains(&id) {
                references.push(id);
            }
        }
    }
    if let Some(m) = &reply_msg {
        let (irt, refs) = reply_threading(m);
        if in_reply_to.is_none() {
            in_reply_to = irt;
        }
        for id in refs {
            if !references.contains(&id) {
                references.push(id);
            }
        }
    }
    if let Some(p) = &in_reply_to {
        let p = p.trim().trim_matches(['<', '>']).to_string();
        if !p.is_empty() && !references.contains(&p) {
            references.push(p);
        }
    }

    let ts = rustbird_mime::now_unix();
    let compose = ComposeMessage {
        from: account.identity(),
        to: to.clone(),
        cc,
        bcc: bcc.clone(),
        subject: subject.clone(),
        text_body,
        html_body,
        attachments,
        date: Some(ts),
        message_id: Some(rustbird_mime::make_message_id(
            ts,
            (ts as u64).wrapping_mul(6364136223846793005),
            &account.email,
        )),
        in_reply_to,
        references,
        signature: account.signature.clone(),
    };

    let raw = rustbird_mime::build_message(&compose);

    if args.has("draft") {
        let key = send::save_draft(&ctx.store, &ctx.profile_dir, Some(account), &raw)?;
        ctx.out(&format!(
            "saved draft {} in {}",
            key,
            account_special_folder(account, FOLDER_DRAFTS)
        ));
        return Ok(());
    }
    if args.has("send-later") {
        let key = send::queue_outbox(&ctx.store, account, &raw)?;
        ctx.out(&format!(
            "queued {} in {}",
            key,
            account_special_folder(account, FOLDER_OUTBOX)
        ));
        return Ok(());
    }
    if account.smtp.is_none() {
        return Err(CliError::Msg(
            "account has no SMTP server configured; use --draft or add --smtp".into(),
        ));
    }
    let sent = send::send_message(&ctx.store, &ctx.profile_dir, account, &compose, &raw)?;
    if let Some(m) = &reply_msg {
        let _ = ctx.store.add_flags(&m.folder, &m.id, Flags::ANSWERED);
    }
    ctx.out(&format!(
        "sent (SMTP: {}) stored as {}:{} in {}",
        sent.server_reply,
        FOLDER_SENT,
        sent.sent_key,
        account_special_folder(account, FOLDER_SENT)
    ));
    Ok(())
}

// ---------------------------------------------------------------- sync

fn sync_cmd(ctx: &Ctx, args: &Args) -> CliResult<()> {
    let profile = ctx.load_profile();
    let accounts: Vec<Account> = match args.opt("account") {
        Some(id) => vec![profile
            .account(id)
            .cloned()
            .ok_or_else(|| usage_err(&format!("no such account '{}'", id)))?],
        None => profile.accounts.clone(),
    };
    if accounts.is_empty() {
        return Err(CliError::Msg("no accounts configured".into()));
    }
    let calendar = args.has("calendar");
    let opts = SyncOptions {
        mail: !calendar || args.has("imap") || args.has("pop3"),
        explicit_imap: args.has("imap"),
        explicit_pop3: args.has("pop3"),
        calendar: if calendar {
            CalendarSync::Required
        } else {
            CalendarSync::Off
        },
        delete_from_server: args.has("delete-from-server"),
    };
    rustbird_app::sync::sync_accounts(&ctx.store, &ctx.profile_dir, &accounts, &opts, &mut |ev| {
        ctx.out(&ev.to_string())
    })?;
    Ok(())
}

// ---------------------------------------------------------------- address book

fn addressbook_cmd(ctx: &Ctx, args: &Args) -> CliResult<()> {
    let sub = args.pos.first().map(|s| s.as_str()).unwrap_or("");
    let mut ab = AddressBook::load(&ctx.profile_dir);
    match sub {
        "list" | "" => {
            if ctx.json {
                ctx.out_json(&serde_json::to_value(&ab.contacts).unwrap());
            } else if ab.contacts.is_empty() {
                ctx.out("(address book empty)");
            } else {
                for c in &ab.contacts {
                    ctx.out(&format!(
                        "{} <{}>{}",
                        c.name,
                        c.emails.join(", "),
                        if c.phones.is_empty() {
                            String::new()
                        } else {
                            format!("  tel {}", c.phones.join(", "))
                        }
                    ));
                }
            }
            Ok(())
        }
        "search" => {
            let q = args.pos.get(1).ok_or_else(|| usage_err("search needs Q"))?;
            let hits = ab.search(q);
            if ctx.json {
                ctx.out_json(&serde_json::to_value(hits.iter().collect::<Vec<_>>()).unwrap());
            } else {
                for c in hits {
                    ctx.out(&format!("{} <{}>", c.name, c.emails.join(", ")));
                }
            }
            Ok(())
        }
        "add" => {
            let name = args.need("name")?.to_string();
            let email = args.need("email")?.to_string();
            ab.upsert(Contact {
                id: String::new(),
                name,
                emails: vec![email],
                phones: args
                    .opt_all("phone")
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                org: args.opt("org").map(|s| s.to_string()),
                notes: args.opt("note").map(|s| s.to_string()),
            });
            ab.save(&ctx.profile_dir)?;
            ctx.out("contact saved");
            Ok(())
        }
        "import" => {
            let file = args
                .pos
                .get(1)
                .ok_or_else(|| usage_err("import needs FILE"))?;
            let text = std::fs::read_to_string(file)?;
            let contacts = AddressBook::from_vcard(&text);
            let n = contacts.len();
            for c in contacts {
                ab.upsert(c);
            }
            ab.save(&ctx.profile_dir)?;
            ctx.out(&format!("imported {} contacts", n));
            Ok(())
        }
        "export" => {
            let vcard = ab.to_vcard();
            match args.pos.get(1) {
                Some(p) if p != "-" => std::fs::write(p, &vcard)?,
                _ => print!("{}", vcard),
            }
            Ok(())
        }
        other => Err(usage_err(&format!(
            "unknown addressbook subcommand '{}'",
            other
        ))),
    }
}
