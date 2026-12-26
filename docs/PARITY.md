# Parity with Thunderbird — honest gaps

Rustbird ports Thunderbird's **mail engine** (`mailnews/`: IMAP, POP3, SMTP,
MIME, Parquet/SQLite/message-file/mbox storage, search, address book, compose) plus local
calendar. Thunderbird is also a full desktop platform; the parts below are
not ported. Nothing here is stubbed silently — each gap is a known boundary.

Parity is tracked on two separate axes because Thunderbird and Rustbird
are two different apps, not one codebase: **functional parity** (does
Rustbird do what Thunderbird does?) and **design parity** (does Rustbird's
UI match Thunderbird's layout, controls and interaction design?).

This ledger is the source for the coverage totals in
[README](../README.md#coverage): one row per Thunderbird feature or
`mailnews/` subsystem in the functional ledger, and one row per UI design
element in the design ledger. **Done** = implemented and test-covered (or
matches Thunderbird's design), **Gaps** = works with the open gaps in
Notes, **Left out** = not implemented, whether by design or pending.

## Coverage ledger

### Mail accounts & store — `mailnews/base`, `local`, `db`, `import`/`export`

| Item | Status | Notes |
|---|---|---|
| Accounts, identities, special-folder recognition | Done | Automatically adopts signed-in Thunderbird saved IMAP/POP3/SMTP passwords and Google/Microsoft OAuth refresh tokens (decrypts Thunderbird key4.db/logins.json when no Primary Password is set, stores passwords only in encrypted .env and tokens in encrypted oauth.json, never accounts.json), re-imports newer Thunderbird credentials and retries once after a rejected login (and forces a refresh-token exchange when a cached OAuth access token is rejected), with explicit Import Thunderbird sign-ins and clickable per-account error indicators that jump to the account; IMAP special-use folders (RFC 6154 `\Sent`/`\Drafts`/`\Trash`/`\Junk`/`\Archive`) sync into the local Sent/Drafts/Trash/Junk/Archive instead of separate copies (`map_remote_folders`); servers without special-use fall back to Thunderbird/Gmail spellings (`Sent Items`, `[Gmail]/Sent Mail`, `Spam`, …) at the top level or under INBOX/`[Gmail]`; passwords referenced by env-var name only (see Security & platform) |
| Folder store, CRUD, move/copy/delete-to-Trash/expunge, flags | Done | Per-folder storage defaults to Parquet + ZeroDuck (queryable header columns) and is selectable between Parquet (compressed), SQLite, CAS + lossless recompression (content-addressed deduplicated compressed blobs), Message files (`.eml` per message) and Mbox (Thunderbird-compatible single file per folder); at-rest AES-256-GCM/AES-128-GCM encryption with envelope keys (master key + wrapped data key); padlock toolbar action opens rotation scope/last-rotation/recovery-key controls, fast rotation rewraps the DEK without rewriting mail, and a full re-encrypt/repair path rewrites every folder with backups, live progress and crash-safe rollback; saved profile data and Gloda index content are encrypted at rest (no plaintext FTS table), key files have restricted permissions, and recovery keys can be exported; choosing a format immediately converts every folder atomically with rollback protection and deletes the other format files (re-selecting the active format also cleans up stale duplicates), so only one database format remains while the app is open; legacy Maildir folders migrated automatically |
| mbox import/export | Done | Split/join with `>From` escaping; the migration path from Thunderbird's default mbox folders |
| Nested local folder hierarchy | Done | Display path `A/B/C` lives in `.A.B.C.parquet` (or the active storage format's extension; Inbox undotted); per-account namespaces via `Account::folder_prefix()` (`<prefix>/Inbox`); IMAP sync preserves the remote hierarchy (`local_folder_for_remote`), so `A/C` and `B/C` no longer collide; parents without their own folder are virtual |
| Gloda global search index (`mailnews/db/gloda`) | Done | Minimized encrypted SQLite index (`gloda.sqlite3`, schema v4) storing only AES-GCM encrypted content/metadata blobs and irreversible search-token hashes (no plaintext content and no FTS table); reconciled incrementally per folder and skipped when the folder's size+mtime fingerprint is unchanged; built/refreshed off the UI thread after startup and after sync, flag edits update it in place, and fresh folders answer interactive searches by decrypting index rows without reopening Parquet; exact matcher verification preserves semantics; stale folders fall back to a parallel cancellable/capped Parquet scan, and non-ASCII search terms never panic in prefix parsing |
| Import from Thunderbird profiles (`.msf` parser, migration wizard) | Done | Startup migration imports Thunderbird mbox folders into the Parquet store, accounts/identities/servers/signatures from `prefs.js`, and saved PDF signatures from the profile's IndexedDB; existing Rustbird accounts keep their ids and settings |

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
| OAuth2/XOAUTH2 for Google: loopback + PKCE sign-in, refresh-token rotation | Done | Tokens in encrypted `oauth.json`; secret env var only; bring your own Google OAuth client; account settings show an OAuth setup guide and sync immediately after sign-in |
| OAuth2/XOAUTH2 for Microsoft 365 / Outlook.com (IMAP/POP3/SMTP) | Done | Entra ID v2 `common` tenant, public client (no secret), rotated refresh tokens persisted; client ID built in (`RUSTBIRD_MICROSOFT_CLIENT_ID`) or `MICROSOFT_OAUTH_CLIENT_ID`; mail only (no Graph calendar) |
| STARTTLS upgrade (IMAP/POP3/SMTP) | Done | Plaintext greeting + capability/EHLO check, then rustls upgrade on the same socket (`connect_imap`/`connect_pop3`/`connect_smtp`); refuses to downgrade when STARTTLS is not advertised; implicit TLS stays on native-tls |
| IMAP IDLE push, CONDSTORE/QRESYNC | Done | GUI INBOX IDLE watcher triggers a normal sync on notifications and skips accounts without usable credentials; CONDSTORE/QRESYNC sync applies server flag changes and vanished messages without re-downloading bodies (state in `sync/<acct>-condstore.json`); poll-on-demand remains the fallback; per-account auth badges (OK / Password missing / App password required / OAuth required), masked app-password field written only to encrypted `.env`, Test login, per-account sync errors, Retry failed accounts and sync-details view in the design app |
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
| Search: `from:`/`to:`/`subject:`/`before:`/`after:`/`has:attachment`/`is:*`, quoted phrases, body text, `tag:NAME` (`tag:"to do"`) | Done | AND-of-terms; Gloda FTS metadata index answers fresh folders and exact matcher verifies, stale folders scan in parallel with a cancellable/capped (2000 results) worker pool; interactive search is debounced, searches every account's folders, shows an animated loading placeholder while running, and clearing the X reloads the previous list asynchronously so huge folders never freeze the click |
| Message filters (rules) | Gaps | Ordered rules in `<profile>/filters.json` (`rustbird-core::filters`): conditions on from/to/cc/to-or-cc/subject/body/any header/size/attachment/tag (contains, is, begins/ends with, negations, size gt/lt), all-of or any-of, optional account scope; actions move-to/mark read/unread/flag/add tag/junk/delete(Trash)/stop. Run on new Inbox mail at IMAP/POP3 sync before junk classification, and on demand (`filter run [--dry-run]`); moves/flags journal to IMAP like manual ones; tag condition and add-tag action. Imports Thunderbird `msgFilterRules.dat` (unsupported terms reported, partial AND rules skipped). GUI: Settings → Message Filters (list with enable/reorder/edit/delete, rule editor, Thunderbird import, Run Now) and a folder-pane "Run filters on this folder" button. Open gaps: no copy/forward/reply/priority actions; no date/status conditions; no filter log |
| Message tags (`nsMsgTagService`, keywords) | Done | Definitions in `<profile>/tags.json` (`TagSet`; missing file = Thunderbird's `$label1`–`$label5` Important/Work/Personal/To Do/Later), per-message keywords in `Mail/message-tags.json` keyed by stored message key, so tags follow moves. IMAP: keywords from FETCH FLAGS become tags at download; local changes push as `+FLAGS/-FLAGS` keyword diffs against a per-UID baseline (`condstore.json`), server changes pull with a three-way merge, a first sync merges (never removes); keywords outside PERMANENTFLAGS (no `\*`) stay local-only; system keywords (`$Forwarded`, `Junk`, `$MDNSent`, …) are not tags. Search `tag:NAME`; filter condition `tag` and action `tag` (imports Thunderbird `AddTag`). CLI `tag …`, `mail tag/untag`; GUI Tag menu (toolbar + row context menu), 1–9/0 keys, list/reading-pane markers, Settings → Tags. Gmail labels (`X-GM-LABELS`) are not mapped to tags |
| Saved searches, virtual folders, regular expressions | Done | Regex terms `/pattern/` or `regex:pattern` on bare text and `from:`/`to:`/`subject:` (case-insensitive); saved searches in `<profile>/searches.json` appear as virtual folders in the folder pane (cross-folder or scoped to one folder), saved from the search box, re-run with the current search terms ANDed in |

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
| Tasks (VTODO), alarms/reminders | Done | `VTODO` parsed/built in `.ics` (summary, due date/time, priority, completed status); calendar sidebar lists tasks across visible calendars with add/complete/delete and due-date dots; `VALARM` `TRIGGER` relative reminders parsed/built, editable in the event editor, and fired as desktop notifications (plus status line) within a 5-minute window |

### Interfaces — XUL mail tab, `jsaccount/`, preferences

| Item | Status | Notes |
|---|---|---|
| Desktop GUI: three-pane mail window, compose/account/address-book dialogs | Done | Native GPUI (`rustbird-gui`) replaces the XUL tab; same profile/store as the CLI |
| Threaded message list (thread pane threads) | Done | Strict threading from `References:`/`In-Reply-To:` (`rustbird_core::threads`, no subject matching, like Thunderbird's default); a reply whose parent is missing hangs off its nearest present ancestor, and replies sharing a missing origin group together; threads sort by newest message; collapsed threads show the reply count and any-unread state; → / ← and View › Expand/Collapse All Threads; View › Threaded turns it off (persisted). Threads stay within one folder; search results are flat |
| CLI with `--json`, plus three-pane terminal UI | Done | Scriptable; ids may be unique prefixes of the message key; bare folder names resolve to the single account folder |
| Rendered HTML mail | Done | Sanitized rich-text rendering of the `text/html` part (`<head>`/`<style>`/`<script>`/hidden preheaders dropped, `cid:` images inlined, remote images blocked until requested); plain-text-only mail stays plain; persisted "View as plain text" override (reading pane + Settings) |
| Background sync (biff) + new-mail notifications | Done | Timer check of every account (Settings: Off/5/10/15/30/60 min); new mail raises a macOS notification (fixed identifier, replaces rather than stacks); IDLE push and startup sync notify, manual Get Messages stays quiet |
| PDF viewer and signing | Done | Clicking a PDF attachment opens a larger resizable Thunderbird-style PDF viewer (single compact toolbar with page navigation, zoom/fit, download, rendered pages); Edit is an explicit action that reveals compact saved-signature cards, Type/Draw/Import signature creation, Thunderbird signature import, add-text/date stamps, drag/resize/arrow-nudge placement with Reset/Remove, rotation-aware stamping and Save edited PDF; Esc unwinds placement first, then edit mode, then closes the viewer |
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

## Design parity ledger

Thunderbird's visual and interaction design, implemented by the second app
`rustbird-design` (binary `rustbird-design`) over the same profile/store as
the functional app. This is separate from the functional ledger above: a
feature can work (functionally Done) while its presentation differs (design
Gaps).

| Item | Status | Notes |
|---|---|---|
| Three-pane mail window (folder pane, message list, reading pane) | Done | Resizable three-pane mail view with drag splitters between folder pane, message list and reading pane |
| Main toolbar (Get Messages, Write, reply/forward/archive/junk/delete, global search) | Done | Thunderbird-style main toolbar with Get Messages, Write, reply/forward/archive/junk/delete, Move To, quick-filter toggle and a global search box; buttons keep their natural width instead of shrinking |
| Folder pane (accounts, special folders, unread counts, saved searches) | Done | Per-account groups in account order, expanded by default: each account header expands/collapses and owns its folders (`<account-prefix>/...`), specials sorted first, nested folders indented 9px per level with truncated leaf labels, 22px full-width rows, unread badges; a virtual All accounts group can be toggled in Settings (on by default) and shows merged Inbox/Sent/Drafts/Trash followed by a collapsible Folders folder containing every account's custom folders (labelled `Folder(email)` only when the folder name is duplicated across accounts); Thunderbird `-<email>` identity suffixes and localized special names map to canonical account Sent/Drafts/Trash/etc.; Local Folders and legacy folders in synthetic groups; saved-search virtual folders with delete, inline New Folder creation, right-click Rename/Delete folder menu (no always-visible row icons), and a minimize button that collapses the pane to a slim special-folder rail for the selected account |
| Message list (columns, sorting, threading, quick filter, indicators) | Done | Column headers (From/Subject/Date/Size) aligned with rows, Subject auto-fits the pane, click-to-sort, drag-resizable columns with horizontal scroll when wider than the pane, threaded view with collapse, quick-filter bar (text/unread/starred/attachments) with toolbar toggle, content-aware quick filter that searches message bodies asynchronously and ranks subject/title matches first, then sender/recipient headers, then content-only matches, right-click message context menu (reply/forward/read/star/archive/move/save/delete), unread/star/attachment indicators |
| Reading pane (headers, HTML rendering, attachments, remote-image bar, reply actions) | Done | Header block with selectable subject (with Thunderbird-style top spacing), sanitized HTML rendering (selectable body text, Ctrl/Cmd+C copies selection), contextual right-click menu: body offers Copy selection (when selected) and Copy message text, subject offers Copy selection (when selected) and Copy subject, sender offers Copy sender; attachments shown as floating compact chips over the reading pane by default (with a Comprehensive attachment design toggle that switches to a detailed footer list), PDF chips open the viewer, compact paragraph spacing, compact top-left remote-image button, reply/forward actions, Move To and Save as .eml |
| Compose window (separate window, To/Cc/Bcc, formatting toolbar, attachments) | Done | Separate compose window with From row showing the active identity plus a compact blue `+` (centered icon, 2px lower) directly beside it that opens an in-place dropdown of other identities and Custom (subtitle "Custom sender address"); Custom accepts `Name <address>` or a bare address, shows the Thunderbird-style warning, and uses red border/text with the shared validation message when invalid; To/Cc/Bcc use removable recipient chips (Enter/comma/semicolon/newline or blur, pasted lists split into chips, normalized `Name <address>`, duplicate/invalid feedback, pending-address hint, Backspace-on-empty removes last chip, arrow-key navigation, full-address tooltips, address-book autocomplete; Bcc reveals from the Cc row), templates, subject, flex-filling body editor with Bold/Italic/Underline/Strike/bulleted/numbered/quote/link/indent/outdent/clear toolbar with live active states and undo/redo, side-by-side and full preview, Ctrl/Cmd+B/I/U/Z/Y, HTML + plain-text multipart output, attachments via picker / drag-and-drop / clipboard paste with image previews and duplicate detection, encrypted autosaved drafts restored across restarts with close/discard confirmation, footer with Send/Save Draft/Send Later/Attach file/Discard, and an OS-specific Ctrl+Enter/Cmd+Enter hint |
| Tabs for mail/calendar/contacts/settings | Done | Icon-only navigation in the title bar (logo at its original left position + spaced Mail, Address Book, Calendar, Tasks (paper clipboard), Settings icons) with the search box on the right; each view is a full main pane |
| Account settings (account list, reorder, identity/OAuth/server form) | Done | Account list with up/down reorder, improved drag-to-reorder (lifted drag chip, hovered target account darkened as it will be replaced), per-account auth status (plain OK text with no status light for working accounts; coloured/clickable problem indicators for missing passwords, OAuth, failed tests or sync errors) and sync-error indicators/tooltips, Retry failed accounts + Sync details actions, and compact form (identity, IMAP/SMTP, security, password env, masked Set app password saved only to encrypted .env, Test login, OAuth client ID/secret env, provider OAuth setup guide, Google/Microsoft sign-in, Gmail/Outlook one-click with immediate sync) inside Settings |
| Settings (full main pane: appearance, sync, junk, storage, backup, profile) | Done | Full-pane Settings tab with Thunderbird-style category sidebar (General, Appearance, Accounts, Junk Filtering, Storage, Profile & Backup), two-column account list/form, mbox import/export, explicit Import Thunderbird action (accounts/identities, mbox mail folders, saved PDF signatures from detected or chosen Thunderbird profiles), About and one Backup section including profile folder + encrypted, high-compression encrypted profile-data backup (opaque binary exports with no identifying header/extension, random Save As names of random length, “Export single file” (key embedded, less safe) or “Export and key” (backup plus separate one-time key, safer; the backup cannot be opened without the key), alarming monospace one-time key panel, profile data files included, legacy v3/v4/v5 import); Appearance includes Reset layout / Reset columns (double-click a column divider to auto-fit), date format (Friendly or Day/Month/Year without leading zeros), optional Show Size, Comprehensive attachment design, Show All accounts and Link URL location; view selection (account/folder/message), sort, threaded collapse, scroll positions and window bounds persist across restarts. Storage offers CAS + lossless recompression, Parquet, Parquet + ZeroDuck, Mbox, Message files (.eml) and SQLite (no option descriptions, slow-to-fast), immediately converting every folder atomically and removing other format files when a format is chosen; the Encryption section contains at-rest encryption choices (AES-256-GCM default, AES-128-GCM, None), envelope key rotation with scope/progress/last-rotation/recovery-key export, key management & recovery details, full re-encrypt & repair, key-file permission restrictions and recovery warnings; padlock toolbar icon/tooltip reflects encryption state and rotation shows progress plus confirmation. Backup includes Re-key saved backup for decryptable exports and documents that store-key rotation does not invalidate old backups. |
| PDF viewer and signing | Done | Clicking a PDF attachment opens a larger resizable Thunderbird-style PDF viewer (single compact toolbar with page navigation, zoom/fit, download, rendered pages); Edit is an explicit action that reveals compact saved-signature cards, Type/Draw/Import signature creation, Thunderbird signature import, add-text/date stamps, drag/resize/arrow-nudge placement with Reset/Remove, rotation-aware stamping and Save edited PDF; Esc unwinds placement first, then edit mode, then closes the viewer |
| Delete confirmation and About dialog | Done | Confirm-before-delete overlay (setting) and About dialog from Settings → Profile & Backup |
| Agent access (MCP server toggle) | Done | Settings toggle starts/stops the read-only loopback MCP server; port configurable in settings.json |
| Address book (contact list, search, add/edit, vCard import/export) | Done | Address Book tab with search, contact list, add/edit/delete contacts and vCard import/export |
| Calendar (Month/Week/Day, sidebar, event editor, tasks) | Done | Full-window calendar with mini month, calendar list, event editor, tasks and reminders |
| Appearance modes (System/Light/Dark) | Done | System follows OS appearance; Light and Dark force the mode |
| Thunderbird themes / custom CSS | Left out | System/Light/Dark only |
| Icons and visual language (Thunderbird SVG icon set, density) | Gaps | gpui-kit icon set and compact spacing; not Thunderbird's icon artwork or density |
| Keyboard shortcuts (Thunderbird mail key bindings) | Gaps | Cmd+, settings, Cmd+1-5 tabs, Delete, Escape, Cmd+Q, Cmd+C, Up/Down/Home/End message navigation, N/R/Shift+R/Ctrl+R/Ctrl+Shift+R/F/Ctrl+L/J/Shift+J/A/M/S mail keys, calendar keys; not every Thunderbird binding |
| Localisation (Fluent) | Left out | UI strings are English-only |

## Deliberate divergences

- **Passwords** resolve env-var first, then the macOS Keychain
  (`password_keychain` item name in accounts.json; the secret itself
  is never in the profile). Non-macOS platforms are env-var only.
- **Folder hierarchy is nested locally** (`.`-separated folder files such
  as `.A.B.C.parquet` for display `A/B/C`), with each account owning a
  `<account-prefix>/` namespace; a remote folder and its parent are
  independent local folders, and parents never created locally stay virtual.
- **Search** is AND-of-terms (indexed for text terms; the background
  Gloda index stores listings too, so fresh folders search quickly)
  with `/pattern/`/`regex:` terms and saved-search virtual folders;
  virtual folders are stored in `searches.json` rather than
  Thunderbird's `.msf` virtual-folder definitions. The title-bar search
  region is excluded from the window-caption drag hitbox so selecting
  text in the search box never moves the window.
