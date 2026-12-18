# Rustbird architecture

Rustbird is a from-scratch Rust implementation of Thunderbird's mail
engine (`mailnews/` in thunderbird-desktop), following the same subsystem
boundaries but with plain Rust types instead of XPCOM interfaces and no
Gecko dependency. One engine serves four frontends: the terminal/scriptable
CLI (`rustbird`), the functional desktop app (`rustbird-gui`), the
design-parity desktop app (`rustbird-design`), and the read-only MCP server.

## Crate graph

The workspace is layered so engine crates never depend on UI crates and
UI-independent logic is shared rather than copy-pasted:

```
Core domain
  rustbird-core        Accounts, folders, messages, flags, search query,
                       address book, spam filter, profile discovery

Engine
  rustbird-mime        RFC 2047/5322 parsing & building, multipart, HTML tokenizer
  rustbird-proto       IMAP, POP3, SMTP, OAuth2, CalDAV wire clients
  rustbird-calendar    iCalendar/VTODO storage, recurrence, TZif, iMIP
  rustbird-store       Parquet folders, encryption, mbox, Gloda search index,
                       UID maps, CONDSTORE/QRESYNC state, Thunderbird migration

Shared services
  rustbird-media       Headless message media: HTML body preparation, remote
                       image fetching, PDF preview/stamping, saved signatures
  rustbird-app         Use-case layer: account provisioning, sync orchestration,
                       SMTP send/drafts/outbox, settings-backup crypto/profile
                       env helpers

Frontends
  rustbird-cli         CLI + crossterm TUI
  rustbird-gui         Functional-parity GPUI desktop app
  rustbird-design      Design-parity GPUI desktop app
  rustbird-mcp         Read-only tool server (stdio + loopback HTTP)
```

Dependency direction: frontends and `rustbird-mcp` depend on the shared
services/engine crates; `rustbird-app` depends on core/store/proto/calendar;
`rustbird-media` depends on `rustbird-core` only (its profile discovery and
atomic file helpers) plus `rustbird-mime`; `rustbird-store` depends on
core/mime/proto; the engine crates only depend on `rustbird-core`. No engine
crate imports GPUI, and the two desktop frontends share all message-media
logic through `rustbird-media` instead of maintaining duplicate copies.

## Subsystem mapping

| Thunderbird (`mailnews/`) | Rustbird | Notes |
|---|---|---|
| `base/` - nsIMsgAccount, nsIMsgFolder, nsIMsgDBHdr, identities | `rustbird-core` (`Account`, `MessageMeta`, `Flags`, `SpecialFolder`) | Serde structs; `special_folder()` recognises TB/IMAP spellings (`Sent Items`, `[Gmail]/Sent Mail`, `Spam`, …); per-account folder namespaces via `Account::folder_prefix()` |
| `base/` search — nsMsgSearchTerm | `rustbird-core::SearchQuery` | AND of terms: `from:`/`to:`/`subject:`/`before:`/`after:`/`has:attachment`/`is:*`/`tag:NAME`, quoted phrases, `/regex/` terms; body search over full messages |
| `addrbook/` - nsIAbCard, vCard | `rustbird-core::AddressBook` | JSON store + vCard 3/4 import/export, merge-by-email upsert |
| `spam/` — adaptive junk filter | `rustbird-core::spam::SpamFilter` | Naive Bayes over prefixed tokens (subject/sender/body/URL hosts), `<profile>/spam.json` token counts; trains only on manual Junk/Not-Junk marks, inactive until ≥100 ham + ≥100 spam, threshold 0.90, address-book whitelist; applied to new mail during sync (`rustbird-app::sync`) via `Store::classify_new_message` |
| `mime/` - libmime (RFC 2047/5322, multipart) | `rustbird-mime` | Hand-written: encoded-words, base64, quoted-printable, nested multipart, RFC 5322 dates, HTML→text fallback |
| `local/` store + mbox | `rustbird-store` | Folder storage defaults to Parquet + DuckDB (`Inbox.parquet` with extra header columns) and is selectable between Parquet (same file without extra columns), SQLite (`.sqlite` database per folder), CAS + lossless recompression (`.cas` content-addressed compressed blobs with duplicate deduplication), Message files (`.maildir/` with one `.eml` per message) and Mbox (`.mbox` Thunderbird-compatible single file per folder; standard plain RFC 5322 when encryption is off); choosing a format immediately converts every folder atomically with backup/rollback and deletes the other format files so only one database format remains; AES-256-GCM / AES-128-GCM / plaintext at-rest options; envelope keys, key rotation/repair and recovery-key export; mbox import/export; legacy Maildir migration |
| `search/` filters (`nsMsgFilter`, `msgFilterRules.dat`) | `rustbird-core::filters`, `Store::apply_filters` | Ordered rules in `<profile>/filters.json`; pure evaluation to a `FilterPlan` (flag changes + first filing action), executed by the store with journaled moves; applied to new Inbox mail during sync before junk classification (`rustbird-app::sync::process_new_message`), on demand via `rustbird filter run`; Thunderbird `msgFilterRules.dat` import |
| `imap/` — nsIMAPProtocol | `rustbird-proto::ImapClient` | LOGIN/CAPABILITY/LIST/SELECT/UID SEARCH/UID FETCH (literals)/UID STORE/MOVE/COPY/APPEND/EXPUNGE/LOGOUT; IDLE push, CONDSTORE/QRESYNC flag/content sync (`rustbird-store::condstore`), STARTTLS upgrade via rustls in `connect_*` |
| `protocols/pop3/` | `rustbird-proto::Pop3Client` | USER/PASS/STAT/LIST/UIDL/RETR/TOP/DELE/CAPA/QUIT, dot-unstuffing |
| `smtp/` | `rustbird-proto::SmtpClient` | EHLO extensions, AUTH PLAIN/LOGIN, MAIL/RCPT, DATA with dot-stuffing |
| `compose/` - msgCompose | `rustbird-mime::build_message` + `rustbird-app::send` | text/plain or text/HTML + mixed attachments; Bcc envelope-only; threading headers; signatures appended at build; drafts/outbox/sent filed by store |
| `db/` Gloda global index | `rustbird-store::gloda` | Minimized encrypted SQLite index (`<profile>/gloda.sqlite3`, schema v4) storing encrypted content/metadata blobs and irreversible search-token hashes (no plaintext content, no FTS table); reconciled incrementally by folder fingerprint in the background and after sync/writes; fresh folders answer searches by decrypting index rows without reopening Parquet, with exact matcher verification and parallel cancellable fallback scan |
| `import/`/`export/` | `rustbird-store` mbox + migration | Thunderbird profile/mbox migration and mbox export |
| Mail service layer (nsIMsgAccountManager, nsIMsgSend, GetNewMessages) | `rustbird-app` | One implementation of sync (IMAP/POP3/CalDAV, per-account filesystem lock so CLI and GUI never sync the same account concurrently), SMTP send + Sent/Drafts/Outbox filing, templates and Gmail/OAuth provisioning |
| Reading-pane rendering, PDF viewer/signing, remote images | `rustbird-media` | Sanitized HTML preparation and `cid:` inlining, opt-in remote-image fetching, PDF page rendering and stamping, saved signature library and Thunderbird signature import; headless and shared by both GPUI apps |
| XUL mail tab, `jsaccount/` | `rustbird-gui`, `rustbird-design`, `rustbird-cli` | GPUI desktop apps with full mail/address-book/calendar/tasks/settings views, compose windows and background sync; CLI/JSON and TUI share the same store |
| Account manager / prefs | `accounts.json`, `settings.json` in the profile | Passwords are referenced by env-var/keychain name only (never plaintext in `accounts.json`); saved app passwords and OAuth tokens live only in encrypted `.env`/`oauth.json` vault envelopes, and signed-in Thunderbird credentials are imported automatically. Settings backup helpers live once in `rustbird-app::backup` and are reused by both desktop apps; exports use opaque binary files, random filenames, AES-256-GCM encryption and gzip maximum compression; profile data files (accounts, settings, contacts, calendars, signatures, searches, …) are included while local mail folders and the Gloda index stay on disk. |

## Storage, encryption and search

- **One selected folder format is the on-disk source of truth.** Each logical
  folder is one Parquet (`.parquet`), SQLite (`.sqlite`), CAS (`.cas`), Mbox
  (`.mbox`) or `.maildir/` directory of `.eml` files in `<profile>/Mail`;
  writes are atomic (temp file/dir + rename). Choosing a format converts every
  folder immediately under the store I/O lock, backs up targets for rollback,
  and deletes the other format files so duplicate databases are not kept.
  Listings parse only the header block of each message; bodies and attachments
  are decoded lazily/on demand.
- **At-rest encryption is configurable and profile data is vaulted.**
  `EncryptionMode` is `Aes256Gcm` (default, `RBENC1\0` + nonce +
  AES-256-GCM), `Aes128Gcm` (`RBENC2\0`, uses the first 128 bits of the same
  store key), or `None` (plaintext). Rows written under any scheme stay
  readable, so changing the setting in Settings → Storage applies to new
  writes without migrating/locking mail. Saved profile data (accounts,
  settings, contacts, calendars, signatures, searches, tags, filters, OAuth
  tokens, `.env`, message tags and compose autosaves) is stored as `RBVAULT1`
  encrypted envelopes and legacy plaintext files upgrade transparently.
  `Mail/.rustbird-key` is a v2 envelope (master key wrapping the DEK, with
  restricted ACL/0600 permissions): fast rotation rewraps the DEK, full
  re-encrypt/repair rewrites folders with backups/progress/rollback, and
  recovery keys can be exported from Storage. Key material is generated with
  the OS CSPRNG and never replaced by a deterministic fallback if the RNG or
  key file is unavailable.
- **Gloda-style search index.** `gloda.sqlite3` stores only encrypted
  content/metadata blobs and irreversible search-token hashes (schema v4;
  no plaintext content and no FTS table). Folder fingerprint `(length, mtime)`
  avoids reindexing unchanged folders; a background reconcile runs after
  startup/sync so interactive search uses the index incrementally. Fresh
  folders are served by decrypting index rows without touching Parquet;
  stale folders or unsupported terms (regex/short tokens) use the cancellable
  parallel scan. Exact `SearchQuery` verification preserves result semantics,
  and flag edits update the index in place instead of forcing a full folder
  reindex.
- **UI work stays off the GPUI thread.** Heavy reads, sync, SMTP, search,
  quick-filter content lookup and Gloda reconciliation run on worker threads
  or GPUI background tasks; the UI communicates with them through channels
  and a single poll loop, with generation counters and cancellation flags
  so stale results are discarded.

## Frontend structure

- `rustbird-design` is split into a small entry/state shell (`main.rs`) and
  feature modules (`mail.rs`, `compose_window.rs`, `settings_tab.rs`,
  `calendar_view.rs`, `tasks_tab.rs`, `addressbook.rs`, `backup.rs`,
  `util.rs`). `rustbird-gui` keeps its own functional-parity layout but uses
  the same `rustbird-app` and `rustbird-media` layers.
- Both apps read the same profile directory (`accounts.json`, `settings.json`,
  `Mail/`, `gloda.sqlite3`, calendars, address book, templates, signatures),
  so switching apps never converts or duplicates mail. Shared logic lives in
  `rustbird-app` (accounts/OAuth/auth-state/test-login, sync events including
  per-account errors, backup/re-key, Thunderbird import, compose recipient
  splitting/validation) and `rustbird-media` (HTML/remote images/PDF/
  signatures), avoiding duplicated compose/account implementations.
- CI runs formatting, Clippy with `-D warnings`, and the full workspace test
  suite on Windows, macOS and Linux (`.github/workflows/ci.yml`).

## Testing

`cargo test --workspace` covers:
- unit: RFC 2047, dates, base64/QP, multipart fixtures, build↔parse
  round-trips, storage/encryption/Gloda search, mbox round-trip, vCard,
  search terms, iCalendar recurrence/reminders, media HTML/PDF/signature
  helpers, compose prefill and custom-sender validation.
- protocol mocks: scripted IMAP/POP3/SMTP servers over real TCP, including
  literal bodies containing CRLF/binary bytes and SMTP dot-stuffing.
- CLI e2e: init → account add (asserts no password in `accounts.json`) →
  draft/send against a mock SMTP server → search/flags/move → mbox
  export/import into a second profile → idempotent IMAP sync → vCard
  round-trip.
- TUI: exercised under a PTY (`script(1)`).
- GUI/design helpers: compose prefill, validation, quick-filter ranking,
  account-form endpoint parsing, and screenshot-verified designs.

## Known seams / future work

- `rustbird-design/src/calendar_view.rs` and `rustbird-gui/src/calendar_view.rs`
  remain separate because their view state is integrated with each app's
  layout; their pure date/recurrence logic already lives in
  `rustbird-calendar`.
- `rustbird-store/src/lib.rs` is still a single large module; the gloda and
  condstore subsystems are already separate and migration/encryption/mbox
  are natural candidates for further splitting. Account-form helpers are
  still duplicated between the two GPUI apps; backup crypto and media
  services have already been consolidated.
- Whole-folder Parquet rewrites on flag edits are simple and atomic but
  write-amplifying for very large folders; a per-folder delta/log or
  column-chunk updater would be the next storage scalability step.
