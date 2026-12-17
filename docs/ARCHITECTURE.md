# Rustbird architecture

Rustbird is a from-scratch Rust implementation of Thunderbird's mail
engine (`mailnews/` in thunderbird-desktop), following the same subsystem
boundaries but with plain Rust types instead of XPCOM interfaces and no
Gecko dependency.

## Subsystem mapping

| Thunderbird (`mailnews/…`) | Rustbird | Notes |
|---|---|---|
| `base/` — nsIMsgAccount, nsIMsgFolder, nsIMsgDBHdr, identities | `rustbird-core` (`Account`, `MessageMeta`, `Flags`, `SpecialFolder`) | Serde structs; `special_folder()` recognises TB/IMAP spellings (`Sent Items`, `[Gmail]/Sent Mail`, `Spam`, …) |
| `base/` search — nsMsgSearchTerm | `rustbird-core::SearchQuery` | AND of terms: `from:`/`to:`/`subject:`/`before:`/`after:`/`has:attachment`/`is:*`, quoted phrases; body search over full messages |
| `addrbook/` — nsIAbCard, vCard | `rustbird-core::AddressBook` | JSON store + vCard 3/4 import/export, merge-by-email upsert |
| `spam/` — adaptive junk filter | `rustbird-core::spam::SpamFilter` | Naive Bayes over prefixed tokens (subject/sender/body/URL hosts), `<profile>/spam.json` token counts; trains only on manual Junk/Not-Junk marks, inactive until ≥100 ham + ≥100 spam, threshold 0.90, address-book whitelist; applied to new mail during sync (`rustbird-app::sync`) via `Store::classify_new_message` |
| `search/` filters (`nsMsgFilter`, `msgFilterRules.dat`) | `rustbird-core::filters`, `Store::apply_filters` | Ordered rules in `<profile>/filters.json`; pure evaluation to a `FilterPlan` (flag changes + first filing action), executed by the store with journaled moves; applied to new Inbox mail during sync before junk classification (`rustbird-app::sync::process_new_message`), on demand via `rustbird filter run`; Thunderbird `msgFilterRules.dat` import |
| `mime/` — libmime (RFC 2047/5322, multipart) | `rustbird-mime` | Hand-written: encoded-words, base64, quoted-printable, nested multipart, RFC 5322 dates incl. obsolete forms, HTML→text fallback |
| `local/` MaildirStore + mbox | `rustbird-store` | Real Maildir (`cur/new/tmp`, `:2,SF` flags) with nested folders via Maildir++ (display `A/B/C` = dir `.A.B.C`); folder CRUD; move/copy/delete→Trash/expunge |
| `imap/` — nsIMAPProtocol | `rustbird-proto::ImapClient` | LOGIN/CAPABILITY/LIST/SELECT/UID SEARCH/UID FETCH (literals)/UID STORE/UID COPY/APPEND/EXPUNGE/LOGOUT; IDLE push, CONDSTORE/QRESYNC flag sync (`rustbird-store::condstore`), STARTTLS upgrade via rustls in `connect_*` |
| `protocols/pop3/` | `rustbird-proto::Pop3Client` | USER/PASS/STAT/LIST/UIDL/RETR/TOP/DELE/CAPA/QUIT, dot-unstuffing |
| `smtp/` | `rustbird-proto::SmtpClient` | EHLO extensions, AUTH PLAIN/LOGIN, MAIL/RCPT, DATA with dot-stuffing |
| `compose/` — msgCompose | `rustbird-mime::build_message` + `rustbird-app::send` | text/alternative + mixed; Bcc envelope-only; `In-Reply-To`/`References` threading headers, account signature (`-- ` separator) appended at build; drafts/outbox/sent handled by store; templates from `<profile>/templates.json` |
| `db/` (mbox folders, Gloda global index) | Maildir + SQLite FTS5 (`rustbird-store::gloda`) | `<profile>/gloda.sqlite3` external-content FTS5 over subject/sender/body, reconciled incrementally (size+mtime) on each search; candidates verified by the exact matcher, full-scan fallback on any index failure; listings read only header blocks |
| Mail service layer (nsIMsgAccountManager, nsIMsgSend, GetNewMessages) | `rustbird-app` | One implementation of sync (IMAP/POP3/CalDAV, exclusive `<profile>/sync/<account>.lock` so CLI and GUI never sync the same account concurrently), SMTP send + Sent/Drafts/Outbox filing, and Gmail provisioning; CLI, TUI and GUI only parse input and render progress |
| `import/`/`export/` | `rustbird-store` mbox + CLI | One-shot mbox ⇄ Maildir conversion |
| XUL mail tab, `jsaccount/` | `rustbird-gui` (GPUI) + `rustbird-cli`/`tui` | Desktop GUI: toolbar, folder pane, message list, reading pane, compose + account + address-book dialogs; CLI (`--json`) and crossterm TUI share the same store; the GUI adds a background-sync timer (biff) + macOS new-mail notifications |
| Account manager / prefs | `accounts.json` in the profile | Passwords referenced by env-var name (checked first) or macOS Keychain item name (service `rustbird`); secrets never in the profile (see README security notes) |

## Design choices

- **Std-only where it matters.** MIME, Maildir, and the three wire
  protocols are implemented directly on `std::io`. Dependencies are just
  serde/serde_json (profile + sync maps), native-tls (implicit TLS),
  crossterm (TUI), and encoding_rs (legacy body/header charsets — the
  same decoder Gecko uses).
- **Streams are a trait.** Every protocol client takes `Box<dyn Io>`
  (`Read + Write + Send`). Production wires `TcpStream`/`TlsStream`;
  tests wire loopback sockets to scripted mock servers, so protocol code
  is exercised byte-for-byte without external servers.
- **Incremental sync via UID maps.** `sync/<acct>-imap.json` maps
  `<folder>#<UIDVALIDITY>#<uid>` → Maildir key, and the POP3 map keyed by
  UIDL. Re-running sync downloads only new mail (verified in the CLI e2e
  test: second sync reports `0 new`).
- **Maildir as the on-disk truth.** Flags in filenames mean the store is
  interoperable and crash-safe per-message (write-tmp-then-rename);
  profile JSON writes are atomic (tmp + rename).

## Testing

`cargo test --workspace` (46 tests):
- unit: RFC 2047, dates (incl. obsolete zones/2-digit years), base64/QP
  vectors, multipart fixture parse, build↔parse round-trip with
  attachments, Maildir lifecycle, mbox round-trip, vCard round-trip,
  search-term matching.
- protocol mocks: scripted IMAP/POP3/SMTP servers over real TCP —
  including IMAP literal bodies containing CRLF/binary bytes and SMTP
  dot-stuffing.
- CLI e2e: drives the compiled binary — init → account (asserts the
  password never reaches `accounts.json`) → draft/send against a mock
  SMTP server → search/flags/move → mbox export/import into a second
  profile → IMAP sync twice (idempotent) → address-book vCard round-trip.
- TUI: exercised under a PTY (script(1)): renders all three panes,
  `d` moves the selected message to Trash, `q` exits 0.
- GUI: unit tests for compose prefill (reply/reply-all/forward quoting,
  recipient parsing, Bcc never emitted) and account-form endpoint
  parsing; the app itself was launched on macOS and screenshot-verified
  (folder pane with live unread counts, message list, reading pane).
- iMIP: unit tests for the iTIP layer (invitation parse, reply build,
  partstat store) plus a live smoke: an invitation mbox imported into
  the profile, Accept clicked in the reading pane — the bar flips to
  Accepted, `invites.json` records the partstat, and the event lands
  in `Calendars/calendar.ics`.
