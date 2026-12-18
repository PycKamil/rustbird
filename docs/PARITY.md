# Parity with Thunderbird — honest gaps

Rustbird ports Thunderbird's **mail engine** (`mailnews/`: IMAP, POP3, SMTP,
MIME, Maildir/mbox storage, search, address book, compose) plus local
calendar. Thunderbird is also a full desktop platform; the parts below are
not ported. Nothing here is stubbed silently — each gap is a known boundary.

This ledger is the source for the coverage totals in
[README](../README.md#coverage): one row per Thunderbird feature or
`mailnews/` subsystem. **Done** = implemented and test-covered, **Gaps** =
works with the open gaps in Notes, **Left out** = not implemented, whether
by design or pending.

## Coverage ledger

### Mail accounts & store — `mailnews/base`, `local`, `db`, `import`/`export`

| Item | Status | Notes |
|---|---|---|
| Accounts, identities, special-folder recognition | Done | IMAP special-use folders (RFC 6154 `\Sent`/`\Drafts`/`\Trash`/`\Junk`/`\Archive`) sync into the local Sent/Drafts/Trash/Junk/Archive instead of separate copies (`map_remote_folders`); servers without special-use fall back to Thunderbird/Gmail spellings (`Sent Items`, `[Gmail]/Sent Mail`, `Spam`, …) at the top level or under INBOX/`[Gmail]`; passwords referenced by env-var name only (see Security & platform) |
| Maildir store, folder CRUD, move/copy/delete-to-Trash/expunge, flags | Done | Real Maildir (`cur/new/tmp`, `:2,SF` flags: seen/answered/flagged/deleted/draft) |
| mbox import/export | Done | Split/join with `>From` escaping; the migration path from Thunderbird's default mbox folders |
| Nested local folder hierarchy | Done | Maildir++ encoding: display path `A/B/C` lives in `.A.B.C/` (flat folders keep legacy `.Name` dirs; Inbox undotted); IMAP sync preserves the remote hierarchy (`local_folder_for_remote`), so `A/C` and `B/C` no longer collide; parents without their own folder dir are virtual; leaf folders downloaded by pre-nesting syncs stay top-level |
| Gloda global search index (`mailnews/db/gloda`) | Done | Persistent SQLite FTS5 index (`gloda.sqlite3`), reconciled incrementally on search (adds/changes/moves/deletes by file size+mtime); text-term candidates narrow the scan and are verified with the exact matcher (prefix-token semantics for indexed terms); falls back to a full scan on any index failure |
| Import from Thunderbird profiles (`.msf` parser, migration wizard) | Left out | mbox import works; profile migration does not |

### MIME — `mailnews/mime`

| Item | Status | Notes |
|---|---|---|
| Parse: multipart/alternative+mixed, attachments, nested `message/rfc822` | Done | Header-block listings; attachment bodies skipped lazily |
| Build: text/alternative + mixed, attachments | Done | Bcc is envelope-only, never emitted as a header |
| RFC 2047 encoded-words, base64/QP, RFC 5322 dates (incl. obsolete forms), address lists | Done | |
| HTML→text fallback | Done | Plain-text fallback derived from the HTML part for html-only mail; reading pane renders the HTML part when present (see Interfaces) |

### Wire protocols & sync — `mailnews/imap`, `protocols/pop3`, `smtp`

| Item | Status | Notes |
|---|---|---|
| IMAP4rev1 core: LOGIN, CAPABILITY, LIST, SELECT, UID SEARCH/FETCH (literals), STORE, COPY, MOVE, APPEND, EXPUNGE, UID EXPUNGE, CREATE/DELETE folder, LOGOUT | Done | |
| POP3: USER/PASS, STAT, LIST, UIDL, RETR, TOP, DELE, CAPA, dot-unstuffing | Done | |
| SMTP: EHLO extensions, AUTH PLAIN/LOGIN, MAIL/RCPT, dot-stuffed DATA | Done | |
| Implicit TLS (993/995/465) via native-tls | Done | |
| OAuth2/XOAUTH2 for Google: loopback + PKCE sign-in, refresh-token rotation | Done | Tokens in `oauth.json` (0600); client secret via env var only; bring your own Google OAuth client |
| OAuth2/XOAUTH2 for Microsoft 365 / Outlook.com (IMAP/POP3/SMTP) | Done | Entra ID v2 `common` tenant, public client (no secret), rotated refresh tokens persisted; client ID built in (`RUSTBIRD_MICROSOFT_CLIENT_ID`) or `MICROSOFT_OAUTH_CLIENT_ID`; mail only (no Graph calendar) |
| STARTTLS upgrade (IMAP/POP3/SMTP) | Done | Plaintext greeting + capability/EHLO check, then rustls upgrade on the same socket (`connect_imap`/`connect_pop3`/`connect_smtp`); refuses to downgrade when STARTTLS is not advertised; implicit TLS stays on native-tls |
| IMAP IDLE push, CONDSTORE/QRESYNC | Done | GUI INBOX IDLE watcher triggers a normal sync on notifications; CONDSTORE/QRESYNC sync applies server flag changes and vanished messages without re-downloading bodies (state in `sync/<acct>-condstore.json`); poll-on-demand remains the fallback |
| Two-way flag + outbound-op sync | Done | Local read/star/answer changes push as `UID STORE` diffs against the last-synced flag baseline; move/delete/junk and folder create/delete are journaled in the store (`outbound-journal.json`) and replayed at sync (UID MOVE, else COPY+\Deleted+EXPUNGE; folder CREATE/DELETE), updating the UID map in place. Sent/Drafts copies are APPENDed to the server (UIDPLUS APPENDUID registered in the UID map). Local folder names resolve to remote ones via the server list + special-folder matching (`[Gmail]/Trash`, `[Gmail]/Spam`, …) |
| Incremental IMAP sync (UIDVALIDITY-aware UID maps) | Done | Re-running sync downloads only new mail |
| Incremental POP3 sync (UIDL maps, optional delete-from-server) | Done | |
| Per-account remote folder exclusions | Done | E.g. `[Gmail]/All Mail`, which would otherwise duplicate every message |

### Compose & search — `mailnews/compose`, `base` search

| Item | Status | Notes |
|---|---|---|
| Compose: To/Cc/Bcc, subject, text + HTML bodies, attachments | Done | |
| Send now / Save Draft / Send Later (Outbox), Sent copy | Done | |
| Reply/Forward quoting in GUI compose | Done | Reply-all recipient handling and Bcc exclusion are unit-tested |
| Threading headers, templates, signatures UI | Done | `In-Reply-To`/`References` emitted from CLI (`--reply`/`--in-reply-to`/`--references`) and GUI replies; account signature appended after `-- ` at build time (CLI `--signature`, GUI account field); templates in `templates.json` (CLI `template` commands + compose `--template`, GUI compose picker) |
| Search: `from:`/`to:`/`subject:`/`before:`/`after:`/`has:attachment`/`is:*`, quoted phrases, body text | Done | AND-of-terms; Gloda FTS index narrows candidates for text terms, exact matcher verifies |
| Message filters (rules) | Gaps | Ordered rules in `<profile>/filters.json` (`rustbird-core::filters`): conditions on from/to/cc/to-or-cc/subject/body/any header/size/attachment/tag (contains, is, begins/ends with, negations, size gt/lt), all-of or any-of, optional account scope; actions move-to/mark read/unread/flag/add tag/junk/delete(Trash)/stop. Run on new Inbox mail at IMAP/POP3 sync before junk classification, and on demand (`filter run [--dry-run]`); moves/flags journal to IMAP like manual ones; tag condition and add-tag action. Imports Thunderbird `msgFilterRules.dat` (unsupported terms reported, partial AND rules skipped). GUI: Settings → Message Filters (list with enable/reorder/edit/delete, rule editor, Thunderbird import, Run Now) and a folder-pane "Run filters on this folder" button. Open gaps: no copy/forward/reply/priority actions; no date/status conditions; no filter log |
| Message tags (`nsMsgTagService`, keywords) | Done | Definitions in `<profile>/tags.json` (`TagSet`; missing file = Thunderbird's `$label1`–`$label5` Important/Work/Personal/To Do/Later), per-message keywords in `Mail/message-tags.json` keyed by Maildir key, so tags follow moves. IMAP: keywords from FETCH FLAGS become tags at download; local changes push as `+FLAGS/-FLAGS` keyword diffs against a per-UID baseline (`condstore.json`), server changes pull with a three-way merge, a first sync merges (never removes); keywords outside PERMANENTFLAGS (no `\*`) stay local-only; system keywords (`$Forwarded`, `Junk`, `$MDNSent`, …) are not tags. Search `tag:NAME`; filter condition `tag` and action `tag` (imports Thunderbird `AddTag`). CLI `tag …`, `mail tag/untag`; GUI Tag menu (toolbar + row context menu), 1–9/0 keys, list/reading-pane markers, Settings → Tags. Gmail labels (`X-GM-LABELS`) are not mapped to tags |
| Saved searches, virtual folders, regular expressions | Left out | See Deliberate divergences |

### Address book & calendar — `mailnews/addrbook`, `calendar/` (Lightning)

| Item | Status | Notes |
|---|---|---|
| Local address book: contacts, search | Done | JSON profile store, merge-by-email upsert |
| vCard 3/4 import/export | Done | |
| CardDAV/remote address books, LDAP | Left out | Local address book only |
| Local calendars: `.ics` storage per calendar, iCalendar import/export | Done | `rustbird-calendar` |
| Calendar GUI (Day/Week/Month) and recurrence | Done | Daily/Weekly/Monthly/Yearly with `COUNT`/`UNTIL`/`BYDAY`/`BYMONTHDAY` |
| Timezone conversion (`TZID`) | Done | TZif zoneinfo parser; `TZID` wall times convert to UTC instants, floating times use the system local zone, recurrence expands in wall-clock space (stays put across DST); offsets beyond the last TZif transition use its last type |
| CalDAV sync (Google Calendar, read-only) | Done | `sync-collection` mirror into local `.ics` calendars via `rustbird-proto::caldav` + `rustbird-calendar::sync`; needs the calendar OAuth scope (re-sign-in for tokens granted before it was added) |
| Meeting invitations from mail | Done | `text/calendar` parts extract as attachments (the organizer's filename is kept); the reading pane shows an iTIP bar (Accept/Tentative/Decline) that replies via SMTP with an `invite.ics` part and imports the event into the calendar; `<profile>/invites.json` tracks the partstat per UID |
| Tasks (VTODO), alarms/reminders | Left out | |

### Interfaces — XUL mail tab, `jsaccount/`, preferences

| Item | Status | Notes |
|---|---|---|
| Desktop GUI: three-pane mail window, compose/account/address-book dialogs | Done | Native GPUI (`rustbird-gui`) replaces the XUL tab; same profile/Maildir as the CLI |
| Threaded message list (thread pane threads) | Done | Strict threading from `References:`/`In-Reply-To:` (`rustbird_core::threads`, no subject matching, like Thunderbird's default); a reply whose parent is missing hangs off its nearest present ancestor, and replies sharing a missing origin group together; threads sort by newest message; collapsed threads show the reply count and any-unread state; → / ← and View › Expand/Collapse All Threads; View › Threaded turns it off (persisted). Threads stay within one folder; search results are flat |
| CLI with `--json`, plus three-pane terminal UI | Done | Scriptable; ids may be unique prefixes of the Maildir key |
| Rendered HTML mail | Done | Sanitized rich-text rendering of the `text/html` part (`<head>`/`<style>`/`<script>`/hidden preheaders dropped, `cid:` images inlined, remote images blocked until requested); plain-text-only mail stays plain; persisted "View as plain text" override (reading pane + Settings) |
| Background sync (biff) + new-mail notifications | Done | Timer check of every account (Settings: Off/5/10/15/30/60 min); new mail raises a macOS notification (fixed identifier, replaces rather than stacks); IDLE push and startup sync notify, manual Get Messages stays quiet |
| Localisation infrastructure (Fluent) | Left out | UI strings are English-only |
| Thunderbird themes | Left out | GUI appearance is System/Light/Dark only |

### Security & platform

| Item | Status | Notes |
|---|---|---|
| Password storage at login-manager/keychain level | Done | macOS Keychain via the `security` tool (service `rustbird`): GUI password field or CLI `--password-keychain ACCT` storing from `--password-env`/`--password`/`--password-stdin`; env var still takes precedence; non-macOS platforms keep env-var-only resolution |
| OpenPGP (Enigmail) & S/MIME signing/encryption | Left out | |
| Junk filtering (Bayesian, `mailnews/spam`) | Done | Adaptive naive-Bayes over subject/sender/body/URL-host tokens (`spam.json` in profile); trains only on manual Junk/Not-Junk marks (GUI button, `mail junk/not-junk`), inactive until ≥100 ham + ≥100 spam trained, 90% threshold, address-book senders whitelisted; applied to new Inbox mail at sync (CLI + GUI) |
| Add-ons/extensions (XPI, WebExtensionExperiment APIs) | Left out | |
| Chat/Matrix, RSS feeds, NNTP newsgroups (`mailnews/news`) | Left out | |
| EWS/Exchange, MAPI (`mailnews/mapi`), mobile sync | Left out | |

### Rustbird-only (no Thunderbird counterpart, excluded from coverage totals)

| Item | Status | Notes |
|---|---|---|
| MCP server: read-only mail/calendar tools for agents | Done (Rustbird-only) | Off by default; stdio or loopback HTTP |

## Deliberate divergences

- **Passwords** resolve env-var first, then the macOS Keychain
  (`password_keychain` item name in accounts.json; the secret itself
  is never in the profile). Non-macOS platforms are env-var only.
- **Folder hierarchy is nested locally** (Maildir++ `.A.B.C` dirs for
  display `A/B/C`); a remote folder and its parent are independent
  local folders, and parents never created locally stay virtual.
- **Search** is AND-of-terms (indexed for text terms) without
  Thunderbird's saved-search/virtual folders or regular expressions.
