<p align="center">
  <img src="crates/rustbird-gui/assets/icon.png" alt="" width="128" height="128">
</p>

<h1 align="center">Rustbird</h1>

<p align="center">
  Thunderbird's mail engine and desktop experience, rebuilt from scratch in
  Rust: IMAP/POP3/SMTP, MIME, encrypted searchable storage, address book,
  calendar, compose, and a Thunderbird-layout three-pane desktop app (GPUI) -
  without the Gecko/XUL runtime.
</p>

<p align="center">
  <a href="#benchmark">Benchmark</a>
  &nbsp;·&nbsp;
  <a href="#coverage">Coverage</a>
  &nbsp;·&nbsp;
  <a href="#build--test">Build</a>
</p>

![Rustbird promo image: the Rustbird app icon above its three-pane mail window with a welcome message open](crates/rustbird-gui/assets/promo.png)

Thunderbird itself is a ~650 MB C++/JS/XUL codebase on top of Gecko.
Rustbird re-implements its mail engine as ordinary Rust crates driven by a
CLI, a terminal UI, and two desktop apps (GPUI - see below): `rustbird-gui`
for functional parity and `rustbird-design` for Thunderbird's visual and
interaction design (published for Windows as a single `rustbird.exe`).
See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for
the subsystem mapping and [docs/PARITY.md](docs/PARITY.md) for what is and
is not ported.

## Highlights (Rustbird 0.4.0)

- **Thunderbird-layout desktop app** (`rustbird-design`): three-pane mail
  window with resizable panes, column sorting, threading, quick filter,
  saved-search virtual folders, Thunderbird-style account/folder groups,
  context menus, HTML reading pane with remote-image blocking, separate
  compose window, Address Book, Calendar/Tasks, and a full Settings pane.
  Settings → General includes **Minimize to tray** (minimize or close keeps
  Rustbird in the Windows notification area with Open/Quit; Ctrl+Q still
  quits), **Show desktop notifications** for new mail and calendar reminders,
  and **Play notification sound**.
- **Encrypted profile and store vault**: mail folders and saved profile data
  (accounts, settings, contacts, calendars, signatures, tags, filters, OAuth
  tokens, `.env` credentials, compose autosaves) are encrypted at rest with
  AES-256-GCM, wrapped by a rotatable envelope key with exported recovery
  keys; passwords stay in encrypted `.env`/OS keychain references, never in
  plaintext `accounts.json`. Search index contents are encrypted too.
- **Thunderbird migration**: first run imports mbox folders,
  accounts/identities/signatures and saved PDF signatures; signed-in
  Thunderbird IMAP/POP3/SMTP passwords and Google/Microsoft OAuth refresh
  tokens are adopted automatically when the Thunderbird profile has no
  Primary Password (and via explicit Import Thunderbird / Import Thunderbird
  sign-ins actions).
- **Gmail and Microsoft 365 / Outlook.com sign-in**: one-click Gmail and
  Outlook account setup, OAuth2 + XOAUTH2 with PKCE/loopback, token refresh
  and rotation; plus IMAP/POP3/SMTP with TLS/STARTTLS, IDLE push and
  CONDSTORE/QRESYNC two-way flag and move sync.
- **Large-mailbox sync**: streamed/batched Parquet folder writes, metadata
  column listings, UID-map backfill for legacy folders, correct RFC 5322
  dates in fast listings, and new-mail reservation that does not hide newly
  arrived messages. Sync now uses TCP_NODELAY, fetches small IMAP batches
  directly without a separate size-prefetch round trip, streams bodies in
  16 MiB batches with RFC822.SIZE allocation hints, reuses the initial
  CONDSTORE SELECT, and stores POP3 downloads in 32-message batches.
- **Fast local storage**: small Parquet row groups/pages with direct
  key-indexed single-row reads; Mbox uses a cached byte-range index so a
  message is read and decrypted without loading the whole folder. An encrypted
  flag-override sidecar makes marking read/starring on Parquet or Mbox edit a
  tiny file instead of rewriting the folder; overlays are baked in on folder
  rewrites, rotation and format conversion. A warmed in-memory plain-text body index makes quick-filter search
  allocation- and decrypt-free while warm, a bounded decoded-message cache
  with background neighbor prefetch makes j/k reading instant, and filtered/
  sorted row lists are cached across re-renders and resize.
- **Selectable storage**: Parquet + DuckDB (default), Parquet, SQLite,
  CAS with lossless recompression, Message files (`.eml`) or
  Thunderbird-compatible Mbox - converted atomically when switched, with
  other format files removed and encrypted at rest.
- **Backups**: opaque binary encrypted exports with random Save As names;
  choose **Export single file** (key embedded) or the safer **Export and
  key** (separate one-time key); backup re-keying and legacy import.
- **Compose, PDF, calendar and contacts**: recipient chips, formatting
  toolbar, preview, drag/paste attachments, encrypted autosaved drafts, send
  later; built-in PDF viewer/editor with saved signatures; Day/Week/Month
  calendar with recurrence/reminders, tasks, vCard address book and iTIP
  invites.
- **Rustbird-only extras**: local CLI/TUI, read-only MCP server for agents
  (stdio or loopback HTTP), message filters/tags, and workspace-wide unit,
  mock-server and CLI end-to-end tests.

**Trademark note:** Rustbird is an independent project and is not affiliated with or endorsed by Mozilla. "Thunderbird" is a trademark of the Mozilla Foundation, used here only to describe compatibility and the `mailnews/` sources credited in [NOTICE](NOTICE).

## Benchmark

Both apps are measured from outside on the same generated Inbox of 5,000
complex messages (43.6 MiB mbox; corpus v2: plain/long quoted-text, HTML
multipart/alternative, 1,760 attachments, nested multipart, encoded-word/
unicode headers) plus a 500-message Archive folder, each in its own fresh
throw-away profile isolated from host mail. Latest measurements below are
Rustbird 0.4.0 (design-parity release app) vs Thunderbird 162.0 and Hyperbox
0.1.72 on Windows 11, Intel Core i7-8750H, 15 GB RAM, 1920x1080 at 125%
scaling (startup/idle 2026-12-20; interactive suite repeated 2026-12-22 after
the stability/streaming/IDLE pass with Rustbird's test profile on Mbox
storage in the same format as Thunderbird (`--rustbird-storage mbox`, the
default); earlier passes are preserved in [`bench/results/`](bench/results)).
Earlier macOS Apple M4 Pro results (2026-12-15) are preserved in
[`bench/results/2026-12-15-1706.md`](bench/results/2026-12-15-1706.md).

### Startup and idle

Median of 5 warm runs after one unmeasured warm-up per app; the whole process
tree is sampled every 250 ms with Win32 process times, memory and I/O counters
(`proc_pid_rusage` on macOS). "Ready" is the first 2 s after the window with
< 10 % of a core in use. Memory is private bytes (Windows; footprint on macOS)
and working-set RSS.

| Metric | Rustbird @ e0a9832 | Thunderbird 162.0 |
|---|---|---|
| Window with the Inbox | **0.86 s** | 1.40 s |
| Ready (CPU settled) | **1.25 s** | 3.00 s |
| CPU time until ready | **0.98 s** | 1.98 s |
| Memory when ready (private, all processes) | **57 MiB** | 447 MiB |
| Peak memory (private, all processes) | **86 MiB** | 447 MiB |
| Peak memory (RSS, all processes) | **114 MiB** | 587 MiB |
| Memory at 90 s (private, all processes) | **51 MiB** | 414 MiB |
| Memory at 90 s (RSS, all processes) | **80 MiB** | 567 MiB |
| Idle CPU, 60-90 s after launch | **0.4 %** of a core | 2.9 % |
| Disk written by 90 s | **0.0 MiB** | 3.3 MiB |
| Processes (peak) | **1** | 6 |
| Quit | **0.06 s** | 0.24 s |
| App install / bundle on disk | **51.2 MiB** | 359.7 MiB |
| Main executable (Thunderbird: + `xul.dll`) | **51.2 MiB** | 205.5 MiB |
| Profile on disk after the runs | **57.6 MiB** | 70.1 MiB |

Raw samples: [`bench/results/2026-12-20-2252.md`](bench/results/2026-12-20-2252.md).
Reproduce with `py bench\bench.py --rustbird-app target\release\rustbird-design.exe`
(or `python3 bench/bench.py` on macOS; `--quick` for a smoke test).

### Interactive scenarios

[`bench/aspects.py`](bench/README.md#interactive-scenarios-windows) drives both
apps through the same actions after a warm-up and measures input-to-first-screen-
change latency (ms, median with p95 in parentheses; `mss` screen capture at
~16 ms cadence), CPU time and private memory (50 ms process-tree sampling).
Rustbird: 6 soak cycles / 48 messages; Thunderbird: 5 cycles / 40 messages.
Raw samples: [`bench/results/aspects-2026-12-22-1445.md`](bench/results/aspects-2026-12-22-1445.md)
(earlier SQLite pass: [`bench/results/aspects-2026-12-22-1418.md`](bench/results/aspects-2026-12-22-1418.md);
Parquet pass: [`bench/results/aspects-2026-12-22-1358.md`](bench/results/aspects-2026-12-22-1358.md);
previous: [`bench/results/aspects-2026-12-21-1236.md`](bench/results/aspects-2026-12-21-1236.md);
original: [`bench/results/aspects-2026-12-20-2318.md`](bench/results/aspects-2026-12-20-2318.md)).

| Scenario | Rustbird median (p95) | Thunderbird median (p95) | Samples |
|---|---:|---:|---:|
| Open plain-text message | **58.8 (66.0) ms** | 112.4 (239.9) ms | 3 |
| Open HTML multipart message | **42.3 (58.9) ms** | 107.5 (132.2) ms | 3 |
| Open message with attachment | **56.9 (75.7) ms** | 128.5 (130.0) ms | 3 |
| Read 20 messages in a row (Down) | **39.1 (73.1) ms** | 324.1 (357.3) ms | 20 |
| Quick-filter search (`invoice`) | **121.0 ms** | 301.1 ms | 1 |
| Folder switch (Inbox -> Archive -> Inbox) | **40.8 (40.8) ms** | 87.3 (105.0) ms | 2 |
| Tabs (Address Book, Calendar, Tasks, Settings) | **85.2 (97.6) ms** | 132.4 (184.1) ms | 4 |
| Reply compose window opens | **43.7 ms** | n/a | 1 |
| Scroll message list (first repaint) | **40.0 ms** | 70.4 ms | 1 |
| Resize window (relayout settle) | **52.8 (53.1) ms** | 64.2 (65.5) ms | 2 |

| CPU / memory | Rustbird | Thunderbird 162.0 |
|---|---|---|
| Idle 10 s CPU / private memory start -> end | **0.00 s / 67 -> 63 MiB** | 0.25 s / 420 -> 422 MiB |
| After suite rest 15 s (private memory start -> end) | **80 -> 76 MiB** | 539 -> 542 MiB |
| Read+rest soak (45 s, private memory start/peak/end) | **66 / 74 / 63 MiB** | 433 / 507 / 505 MiB |
| Soak rest idle CPU | **0.1 %** of a core | 0.8 % |
| Compose window open CPU time | **0.05 s** | 0.28 s |
| Open 20 messages in a row CPU time | **0.08 s** | 1.83 s |
| Quick-filter search CPU time | **0.05 s** | 0.42 s |
| Read 20 messages private memory peak | **71 MiB** | 585 MiB |

With Rustbird's test profile on Mbox storage - the same mailbox format
Thunderbird uses, with encrypted storage and a flag-edit overlay plus cached
byte-range message reads - latencies remain in the same band as the Parquet
and SQLite passes: read-20 improved to 39.1 ms, folders 40.8 ms, scroll
40.0 ms and resize 52.8 ms, while plain open (58.8 ms) and search (121.0 ms)
landed on slower samples. Memory stayed flat (idle 67 MiB, soak 66/74/63 MiB)
and Rustbird leads Thunderbird on every measured scenario; Thunderbird's
compose window did not verify in this run (`n/a`).

#### Hyperbox 0.1.72 comparison

[Hyperbox](https://github.com/daedlock/hyperbox) (Rust + Qt 6/QML, installed
from its verified official Windows 0.1.72 installer) was measured with the
same Win32/mss harness in its isolated `--demo` mode: 16 demo threads for
interactive latency and `HYPERBOX_DEMO_COPIES=300` (4,800 threads) for scale.
Its demo mail is lighter than the generated 5,000-message Rustbird corpus, so
treat this as directional; details and raw file:
[`bench/results/hyperbox-2026-12-21.md`](bench/results/hyperbox-2026-12-21.md).

| Metric | Hyperbox 0.1.72 | Rustbird 0.4.0 |
|---|---:|---:|
| Time to window | 0.8-1.0 s | **0.86 s** |
| Idle private memory (demo, 16 threads) | 286.5 MiB | **67 MiB** (5,000 msgs) |
| Rest private memory after interactions | 336.7 MiB | **76 MiB** |
| Private memory at 4,800 threads / 5,000 msgs | 652.8 MiB | **~67 MiB** |
| Open message (click -> reading repaint) | 106 ms median (88-235) | **58.8 ms** |
| Read 20 messages (Down) | 179 ms median | **39.1 ms** |
| Quick-filter search `invoice` | **71.8 ms** | 121.0 ms |
| Resize relayout settle | 100.9 ms | **52.8 ms** |

What the numbers say: Rustbird shows its window ~1.6x sooner than Thunderbird,
uses roughly one-sixth of its private memory (and a flat read/rest soak), and
leads Thunderbird on every measured interactive scenario in this Mbox pass.
Against Hyperbox on this Windows machine, Rustbird is
faster at opening/reading mail, compose and resize and uses 4-9x less memory;
Hyperbox's Qt/QML search is still faster (71.8 vs 121.0 ms). Folder/tab
switches and single-pass scroll/resize metrics are noisy on this busy desktop;
Thunderbird's resize capture included one slow relayout. This suite is
offline: network sync, real mail and installers are not included.
Thunderbird/Windows uses private bytes instead of macOS `phys_footprint`, so
compare within a platform, not across the two tables.

## Coverage

<!-- coverage:start -->
Parity is tracked on two separate axes, each with its own app over the same
profile and store: **functional parity** (`rustbird-gui`) and **design parity**
(`rustbird-design`). An item is one row of the matching ledger in
[docs/PARITY.md](docs/PARITY.md): a `mailnews/` subsystem or a user-facing feature.

### Functional parity — `rustbird-gui`

**45 of 52 items done (87%).** 44 match Thunderbird's behaviour, 1 works with open gaps, and 7 are left out. Rustbird ports the mail engine; Thunderbird's Gecko/XUL platform is replaced (GPUI), not ported. One more item, the MCP server, is Rustbird-only and excluded from these totals.

```mermaid
%%{init: {"theme": "base", "themeVariables": {"pie1": "#2da44e", "pie2": "#d4a72c", "pie3": "#8c959f", "pie4": "#cf222e", "pieStrokeColor": "#ffffff", "pieOuterStrokeColor": "#ffffff", "pieSectionTextColor": "#ffffff", "pieLegendTextColor": "#8c959f", "pieTitleTextColor": "#8c959f"}}}%%
pie showData
    "Matches Thunderbird" : 44
    "Works, with open gaps" : 1
    "Left out / not yet ported" : 7
```

<details><summary>Functional parity by area</summary>

| What | Matches | With gaps | Left out | Done |
|---|---:|---:|---:|---|
| Mail accounts & store: Maildir, mbox, folders, search index | 6 | 0 | 0 | `████████████████████` 100% |
| MIME: parse/build, RFC 2047, HTML→text | 4 | 0 | 0 | `████████████████████` 100% |
| Wire protocols & sync: IMAP, POP3, SMTP, TLS, OAuth2 | 11 | 0 | 0 | `████████████████████` 100% |
| Compose & search: editor, drafts/outbox, threading, filters, tags, search | 7 | 1 | 0 | `████████████████████` 100% |
| Address book & calendar: local contacts, .ics, recurrence | 8 | 0 | 1 | `██████████████████░░` 89% |
| Interfaces: GPUI GUI, threads, CLI, TUI, HTML mail, PDF signing | 6 | 0 | 2 | `███████████████░░░░░` 75% |
| Security & platform: passwords, encryption, add-ons | 2 | 0 | 4 | `███████░░░░░░░░░░░░░` 33% |
| Rustbird-only: MCP server for agents | 1 | 0 | 0 | `████████████████████` 100% |
| **All** | **44** | **1** | **7** | `█████████████████░░░` 87% |

"Done" is implemented (matches + with-gaps) over all items in the area; **All** excludes the Rustbird-only row. One partial item remains: message filters (CLI, GUI editor, applied at sync) support a subset of Thunderbird's conditions and actions — no copy/forward/reply/priority actions or date/status conditions yet (see [docs/PARITY.md](docs/PARITY.md)).

</details>

### Design parity — `rustbird-design`

**15 of 19 items done (79%).** 15 match Thunderbird's visual/interaction design, 2 work with open gaps, and 2 are left out.

```mermaid
%%{init: {"theme": "base", "themeVariables": {"pie1": "#2da44e", "pie2": "#d4a72c", "pie3": "#8c959f", "pie4": "#cf222e", "pieStrokeColor": "#ffffff", "pieOuterStrokeColor": "#ffffff", "pieSectionTextColor": "#ffffff", "pieLegendTextColor": "#8c959f", "pieTitleTextColor": "#8c959f"}}}%%
pie showData
    "Matches Thunderbird" : 15
    "Works, with open gaps" : 2
    "Left out / not yet ported" : 2
```

<details><summary>Design parity by area</summary>

| What | Matches | With gaps | Left out | Done |
|---|---:|---:|---:|---|
| **All** | **15** | **2** | **2** | `████████████████░░░░` 79% |

The design ledger is in [docs/PARITY.md](docs/PARITY.md#design-parity-ledger).

</details>
<!-- coverage:end -->

Left out on purpose or not yet ported: the Gecko/XUL runtime (replaced by GPUI), CardDAV/LDAP, OpenPGP/S-MIME, add-ons, chat/RSS/NNTP, EWS/MAPI/mobile sync, Fluent localisation, and Thunderbird themes — every row is in [docs/PARITY.md](docs/PARITY.md), nothing is stubbed silently.

## Build & test
```sh
cargo build --release        # binaries: rustbird, rustbird-gui, rustbird-design
cargo test --workspace       # unit + mock-server + CLI e2e tests
```

Requires a stable Rust toolchain. Dependencies: `serde`, `serde_json`,
`native-tls`, `crossterm`, `gpui-kit`, `rfd`.

## GUI

```sh
cargo run -p rustbird-gui --release            # or ./target/release/rustbird-gui
rustbird-gui --profile DIR                     # same profile as the CLI

# Design-parity app (Thunderbird layout: tabs, toolbar, resizable panes,
# separate compose window, Settings/Address Book/Calendar/Tasks tabs)
cargo run -p rustbird-design --release         # or ./target/release/rustbird-design
rustbird-design --profile DIR                  # same profile/store as rustbird-gui
```
On macOS, `gpui-kit` brings the platform backend (including `font-kit`
text rendering), so building does not require the Metal compiler
(`metal`/`metallib` from a full Xcode install).

For a bundled macOS app (Dock/Finder icon from
`crates/rustbird-gui/assets/icon.icns`, ad-hoc signed):

```sh
./scripts/build-app.sh   # -> target/release/Rustbird.app
open target/release/Rustbird.app
```

Signed and notarized macOS release builds come from
`scripts/release.sh`; Linux and Windows builds from the GitHub Actions
release workflow. See [docs/RELEASING.md](docs/RELEASING.md).

Building on Linux needs the GPUI and keyring system libraries, e.g. on
Debian/Ubuntu: `pkg-config clang libxkbcommon-x11-dev libwayland-dev
libx11-xcb-dev libfontconfig-dev libvulkan-dev libssl-dev
libdbus-1-dev` (the full list is in `.github/workflows/release.yml`).

Regenerate the icon assets from the source artwork with
`packaging/macos/generate-icons.py`.

Thunderbird-style three-pane mail window (GPUI, no webview).

The GUI is built with [GPUI Kit](https://github.com/longbridge/gpui-kit)
(`gpui-kit` 1.x: GPUI + styled components + Lucide icons, one dependency):
kit `Button`/`Avatar`/`Switch`/icons throughout. Appearance (Settings →
Appearance) is System (follows OS light/dark live) or forced Light/Dark,
persisted in `settings.json`; brand primary `#0060df` in both modes.

- Navigation rail (Mail / Calendar, Contacts, Accounts, Settings;
  Cmd+1 / Cmd+2 switch sections, last section is remembered).
- Mail toolbar (folder search, Get Messages); New message in the folder
  pane; Reply/Reply All/Forward/Flag/Archive/Junk/Delete in the reading pane.
- Left folder pane with unread-count badges and saved-search virtual
  folders; centre message list with
  sender avatars (unread bold + dot, flag marker, attachment `@`);
  right reading pane (selectable — drag to select, Cmd+C copies; URLs
  highlighted): the `text/html` part rendered sanitized when present
  (remote images blocked until requested, `cid:` images inlined) and
  plain text unchanged for plain-only mail, with a "View as plain text"
  toggle; full headers, floating compact attachment chips (Save and
  open-PDF actions; a Comprehensive attachment design setting switches
  to a detailed footer list), and collapsible HTML source.
- In-app PDF viewer and editor: clicking a PDF opens a resizable
  Thunderbird-style viewer with page navigation, zoom/fit and download;
  Edit is a separate action opening compact saved-signature cards
  (Type / Draw / Import), Thunderbird saved-signature import, add-text
  and date stamps, rendered page preview, drag/resize/arrow-nudge
  placement, and rotation-aware stamping that saves an edited copy.
- Settings is a full main pane (Appearance, accounts, sync, storage,
  profile import/export, backup), with Reset layout / Reset columns controls
  and persistence of pane/column widths, selected account/folder/message,
  sorting, threaded collapse state, scroll positions and window size/position. Backup offers **Export single file** (one encrypted file with the key embedded; convenient but less safe) and **Export and key** (the backup plus a separate one-time key; safer, and the two are not the same — store the key apart); exports are opaque binary with no
  identifying header/extension and Save As suggests a random alphanumeric
  name of random length so a found file does not reveal what it is. Stored
  mail defaults to Parquet + DuckDB (queryable header columns) and can be
  switched in Storage to Parquet (compressed), SQLite (fast database),
  CAS + lossless recompression (content-addressed, deduplicated compressed
  blobs), Message files (one .eml per message) or Mbox (Thunderbird-compatible
  single file per folder), encrypted at rest with AES-256-GCM (or AES-128-GCM /
  None selectable in Storage). Choosing a format immediately converts every
  folder atomically with rollback protection and removes the other format's
  files, so only the selected database format is kept while the app is open.
  Keys use envelope encryption: a rotatable master
  key wraps a data-encryption key, so the padlock beside Move To rotates the
  master key near-instantly without rewriting mail; Storage also offers a full
  re-encrypt/repair pass with live per-folder progress, last-rotation metadata,
  explicit recovery-key export and key-file ACLs. Saved profile data (accounts,
  settings, contacts, calendars, signatures, searches, tags, filters, OAuth
  tokens, `.env` credentials and compose autosaves) is encrypted with the same
  data key; legacy plaintext profiles are upgraded transparently. The Gloda
  index stores only encrypted metadata blobs and irreversible hashed search
  tokens. Mbox import/export remains available for migration. On first
  run, Thunderbird
  mbox folders, accounts/identities/signatures, and saved PDF signatures
  are migrated automatically; Settings -> Backup also has an explicit
  **Import Thunderbird** button for re-importing accounts, mail folders
  and saved PDF signatures from detected or chosen Thunderbird profiles.
- Compose dialog: From picker (including custom sender address), To/Cc/Bcc
  recipient chips with validation, contact autocomplete, full-address
  tooltips, arrow-key chip navigation, Backspace removal and pasted-list
  splitting; formatting toolbar (bold, italic, underline, strike, lists,
  quote, links, indent/outdent, undo/redo with live active states,
  side-by-side/full preview); attachments via picker, drag-and-drop and
  clipboard paste with image previews and duplicate detection; encrypted
  autosaved drafts restored across restarts plus a save/discard prompt on
  close; Send / Save Draft / Send Later, Ctrl+Enter (or Cmd+Enter) to send.
- Account Settings dialog (add/remove accounts, same env-var password
  rule, masked app-password field written only to encrypted `.env`, Test
  login, per-account OK/Password missing/App password/OAuth badges, OAuth
  setup guide, per-account sync errors with Retry failed accounts and a
  sync-details view; **automatically adopts signed-in Thunderbird saved
  passwords and OAuth refresh tokens** by decrypting Thunderbird's local
  `key4.db`/`logins.json` when the profile has an empty Primary Password,
  with an explicit **Import Thunderbird sign-ins** button in Accounts;
  error indicators are clickable and jump to the affected account instead
  of oversized hover tooltips), Address Book dialog
  (search/add/import/export vCard).
- Calendar view (full window): Day / Week / Month layouts with
  colour-coded events from every visible calendar, an all-day lane,
  overlapping events side by side, and a now-line; sidebar with a mini
  month, calendar list (show/hide, per-calendar `.ics` import/export, new
  calendar). Click an hour slot (or double-click a month cell) to create
  an event, click an event to edit/move/delete it (all-day,
  Daily/Weekly/Monthly/Yearly recurrence), with per-event reminders
  (minutes before, desktop notification) and a sidebar task list (VTODO:
  add, complete, delete, due dates). Keys: T today, ←/→ navigate,
  D/W/M view, N new event.
  Get Messages also syncs Google Calendar into local calendars
  (read-only CalDAV mirror) for signed-in accounts; CLI equivalent is
  `rustbird sync --calendar`. Sign-ins granted before the calendar
  OAuth scope was added must sign in again once.
- Sync and SMTP send run on background threads; the status bar shows
  progress and results. All state lives in the same profile/store
  as the CLI - the two front-ends are interchangeable.
- Background sync (Settings → General → Background sync): every
  account is checked on a timer (Off/5/10/15/30/60 min - Thunderbird's
  biff interval); new mail or a due calendar reminder raises a native
  desktop notification (Windows toast or macOS notification center, fixed
  tag so mail updates replace rather than stack) with an optional sound.
  IDLE push and the startup sync notify too; the manual Get Messages
  button stays quiet. Settings -> General also controls Minimize to tray
  (Windows notification-area icon with Open/Quit; Ctrl+Q quits directly).

## Quick start

```sh
export RUSTBIRD_HOME=~/.rustbird          # or pass --profile DIR anywhere
export MYMAIL_PW='…'                       # password lives in env, never on disk

rustbird init
rustbird account add --email you@example.com --name "You"
  --imap mail.example.com:993 --imap-user you --imap-security tls
  --smtp mail.example.com:465  --smtp-user you  --smtp-security tls
  --password-env MYMAIL_PW

rustbird sync --imap                     # download new mail (incremental)
rustbird mail list                       # Inbox
rustbird mail search from:alice is:unread
rustbird mail read <id-prefix>
rustbird compose --to bob@example.com --subject "Hi" --body "Hello"   # sends via SMTP
rustbird compose --to bob@example.com --subject "Later" --body-file draft.txt --draft
rustbird tui                             # three-pane terminal UI
```

## Commands

| Area | Commands |
|---|---|
| Profile | `init` |
| Accounts | `account add`, `account list` |
| Folders | `folder list\|create\|delete` |
| Mail | `mail list\|read\|search\|flags\|tag\|untag\|delete\|move\|junk\|not-junk`, `compose`, `import-mbox`, `export-mbox` |
| Tags | `tag list\|add\|rename\|color\|delete` (Thunderbird-compatible; synced as IMAP keywords) |
| Network | `sync [--imap\|--pop3] [--delete-from-server] [--calendar]` |
| Address book | `addressbook list\|search\|add\|import\|export` (vCard) |
| UI | `tui` |

Every command accepts `--json` for machine-readable output (list/search/
account/addressbook). Mail ids may be given as any unique prefix/substring
of the printed message key. Bare folder names like `Inbox` or `Drafts`
resolve to the matching folder of the single configured account; use the
full `<account-prefix>/<folder>` name when several accounts have one.

Search syntax (whitespace = AND): bare words match subject/from/to/body;
`from:`, `to:`, `subject:`, `before:YYYY-MM-DD`, `after:YYYY-MM-DD`,
`has:attachment`, `is:unread|read|flagged|deleted`, `tag:NAME` (`tag:"to do"`); `"quoted phrases"` work;
`/regex/` or `regex:pattern` terms match case-insensitively (also after
`from:`/`to:`/`subject:`). In the GUI, searches can be saved as virtual
folders (`searches.json`), and message filters/tags are available in the GUI,
CLI and sync pipeline; Thunderbird `msgFilterRules.dat` imports are supported.

## Profile layout

```
$RUSTBIRD_HOME/
  accounts.json      accounts + server settings (password = env-var/keychain *name* only)
  addressbook.json   local contacts
  templates.json     compose templates (CLI `template` commands)
  searches.json      saved searches / virtual folders (GUI)
  spam.json          junk-filter training counts (tokens)
  tags.json          tag definitions: name, color, IMAP keyword (default: Thunderbird's five)
  gloda.sqlite3      search index (encrypted content/metadata blobs, no plaintext terms; reconciled in background)
  Calendars/<id>.ics   local calendars (iCalendar, one file per calendar)
  sync/<acct>-imap.json, <acct>-pop3.json, <acct>-condstore.json   server UID/UIDL/modseq maps
  Mail/
    .rustbird-key        v2 key file: master key + wrapped data key (auto-generated; 0600/ACL restricted)
    .rustbird-rotation.json   last key rotation metadata
    message-tags.json    encrypted tag keywords per message key (follow moves)
    message-flags.json   encrypted flag-edit overlay for Parquet/Mbox folders
    Inbox.parquet        local Inbox; .Sent.parquet/.Drafts.parquet/... for specials (or .sqlite/.mbox/.cas/.maildir by chosen format)
    .A.B.C.parquet       nested local folder A/B/C
    .<prefix>.Inbox.parquet   per-account folder namespace, e.g. acc-me/Inbox
```

Each logical folder is one file (`.parquet`, `.sqlite`, `.cas`, `.mbox` or a
`.maildir/` directory of `.eml` files), chosen in Settings -> Storage
(default: Parquet + DuckDB). Choosing a format immediately converts every
folder atomically and removes the other format files, leaving only one
database format. Writes are atomic and encrypted at rest with the profile's store key
(AES-256-GCM by default). Legacy Maildir folders are migrated automatically;
mbox import/export is supported for migration from Thunderbird's default
mbox folders.

## Security notes

- Saved profile data is encrypted at rest with the profile data key; the
  `Mail/.rustbird-key` master key is the recovery secret - losing it makes
  encrypted mail and saved profile data unrecoverable, so export an offline
  recovery key from Settings -> Storage. Login passwords remain env/keychain
  references and the masked "Set app password" field writes only to the
  encrypted `<profile>/.env` (mode 0600 / restricted ACL), never accounts.json.
  Backups carry independent random backup keys; rotating the store key does
  not invalidate old backups, and Settings -> Backup offers Re-key saved
  backup for decryptable exports.
- Passwords are **never written to plaintext accounts.json**: accounts reference
  them by environment-variable name (`--password-env VAR`, checked
  first) or by OS keychain item name (`--password-keychain ACCT`
  in the CLI, keychain fields in GUI Account Settings; service
  `rustbird`): the macOS Keychain via the `security` tool, the Secret
  Service (GNOME Keyring / KWallet) on Linux, Credential Manager on
  Windows.
- Implicit TLS (ports 993/995/465) via `native-tls`; STARTTLS
  (`starttls` security) upgrades the plain connection after the
  greeting via `rustls` (IMAP CAPABILITY / POP3 STLS / SMTP EHLO
  checks; refuses to downgrade when not advertised).
- No message encryption/signing (OpenPGP/S-MIME) yet — see PARITY.md.
- **Thunderbird sign-in import:** When Thunderbird is signed in on the same
  machine, Rustbird can decrypt the profile's saved IMAP/POP3/SMTP passwords
  and OAuth refresh tokens (Google/Microsoft) and install them into the
  encrypted `.env`/`oauth.json` (never `accounts.json`). Imported OAuth
  tokens are refreshed using Thunderbird's public open-source client
  identifiers so existing Thunderbird sessions keep working; you can still
  sign in with your own OAuth client in Account Settings. Profiles with a
  Thunderbird Primary Password cannot be auto-decrypted and report that
  clearly.
- **OAuth2 (Gmail/Google Workspace):** Rustbird ships **no** OAuth client.
  Register your own Google Cloud OAuth client (type **Desktop app**:
  console.cloud.google.com → APIs & Services → Credentials → Create OAuth
  client ID) and supply its ID/secret via the environment: exported vars,
  a `<profile>/.env` file (mode 0600; template: `.env.example` at the repo
  root), or `./.env`. Flow is loopback + PKCE like upstream Thunderbird.

  Fastest path — one-click Gmail sign-in once `GOOGLE_OAUTH_CLIENT_ID` and
  `GOOGLE_OAUTH_SECRET` are set (env or `<profile>/.env`): in the GUI press
  **Add Gmail (one click)** in Account Settings (or CLI:
  `rustbird account gmail`). Browser sign-in only; the account is created
  from the signed-in email (ID token) with Gmail hosts and
  `[Gmail]/All Mail` excluded:

  ```sh
  rustbird account gmail        # or the GUI one-click button
  rustbird sync --imap          # XOAUTH2 from now on
  ```

  Manual equivalent:

  ```sh
  rustbird account add --email you@gmail.com --name You \
    --imap imap.gmail.com:993 --imap-user you@gmail.com --imap-security tls \
    --smtp smtp.gmail.com:465 --smtp-user you@gmail.com --smtp-security tls \
    --oauth-client-id "$GOOGLE_OAUTH_CLIENT_ID" \
    --oauth-client-secret-env GOOGLE_OAUTH_SECRET \
    --exclude-folder '[Gmail]/All Mail'
  rustbird account oauth                 # browser sign-in (loopback + PKCE)
  ```

  Or pass your own client explicitly (`--oauth-client-id … --oauth-client-secret-env VAR`,
  secret read from the named env var / `.env`, never stored in the profile).
  Profiles created with older Rustbird builds used a built-in client that no
  longer ships: re-run sign-in (`rustbird account oauth` / GUI "Sign in with
  Google") with your own client to replace the stored refresh token.

  Refresh/access tokens live in `<profile>/oauth.json` (mode 0600).
  `--exclude-folder` (repeatable, `*` = prefix) skips remote folders at
  sync time - recommended for `[Gmail]/All Mail`, which would otherwise
  duplicate every message. The GUI also provides the manual fields and
  a "Sign in with Google"/"Sign in with Microsoft" button in Account
  Settings (blank OAuth fields = `GOOGLE_OAUTH_CLIENT_ID`/`GOOGLE_OAUTH_SECRET`
  or `MICROSOFT_OAUTH_CLIENT_ID` from env or `<profile>/.env`).

- **Microsoft 365 / Outlook.com (OAuth, no password):** Microsoft disables
  basic IMAP/POP/SMTP password login for these accounts. Register a public
  Entra ID app (redirect URI `http://localhost`) and put
  `MICROSOFT_OAUTH_CLIENT_ID` in `<profile>/.env` (or build with
  `RUSTBIRD_MICROSOFT_CLIENT_ID`), then use **Sign in with Microsoft** in
  Settings -> Accounts (or `rustbird account oauth --provider microsoft
  --account ID`, or `rustbird account outlook` for a new account). No
  client secret is needed for Microsoft. Gmail IMAP likewise requires a
  Google App Password or Google OAuth; normal account passwords are rejected
  by Google.

- **OAuth2 (Microsoft 365 / Outlook.com / Hotmail):** Microsoft has turned
  off password login for these accounts; sign in with Microsoft instead.
  In the GUI press **Add Microsoft 365 / Outlook (one click)** in Account
  Settings, or:

  ```sh
  rustbird account outlook      # browser sign-in, account auto-created
  rustbird sync --imap
  ```

  The account uses `outlook.office365.com` (IMAP 993 / POP3 995) and
  `smtp.office365.com:587` (STARTTLS) with XOAUTH2. Mail only: Microsoft
  365 has no CalDAV, so calendars are not synced for these accounts.

  The Microsoft client is a *public* client (no secret). Release builds
  bake its ID in via `RUSTBIRD_MICROSOFT_CLIENT_ID=<id> cargo build …`;
  otherwise set `MICROSOFT_OAUTH_CLIENT_ID` (env or `<profile>/.env`). To
  register one: Microsoft Entra admin center → App registrations → New
  registration; supported account types "Accounts in any organizational
  directory and personal Microsoft accounts"; platform **Mobile and desktop
  applications** with redirect URI `http://localhost`; enable "Allow
  public client flows"; API permissions (Office 365 Exchange Online, or
  search "outlook.office.com"): `IMAP.AccessAsUser.All`,
  `POP.AccessAsUser.All`, `SMTP.Send`, plus `offline_access`, `openid`,
  `email`. Work/school tenants may require admin consent unless the app's
  publisher is verified, and tenant admins can disable IMAP/POP/SMTP AUTH
  per mailbox.


## MCP server (agents)

Rustbird can serve [MCP](https://modelcontextprotocol.io) tools so an AI
agent can look up mail and calendar events. **Read-only** and **off by
default**. Tools: `list_accounts`, `list_folders`, `list_mail`,
`search_mail`, `get_message`, `list_calendars`, `list_events`
(recurring events expanded; body text capped, no attachment contents).

Two transports, same profile data:

- **GUI Settings → Agent access (MCP) → Enable MCP server**: serves
  Streamable HTTP on `http://127.0.0.1:8787/mcp` while the app runs
  (loopback only; change `mcp_port` in `<profile>/settings.json`).
- **CLI stdio** (for clients that spawn a command):

  ```sh
  rustbird mcp [--profile DIR]            # stdio
  rustbird mcp --http [--port N]          # loopback HTTP, foreground
  ```

  Claude Desktop-style config:

  ```json
  {
    "mcpServers": {
      "rustbird": {
        "command": "/absolute/path/to/rustbird",
        "args": ["--profile", "/path/to/profile", "mcp"]
      }
    }
  }
  ```

  HTTP clients point at `http://127.0.0.1:8787/mcp` with the GUI
  toggle on. `search_mail` accepts the CLI search syntax (`from:X`,
  `is:unread`, `before:YYYY-MM-DD`, …); `list_events` accepts
  `from`/`to` as ISO dates or epoch seconds.

## Crates

| Crate | Role |
|---|---|
| `rustbird-core` | domain model: accounts, folders, flags, search queries, address book, dates |
| `rustbird-mime` | RFC 5322/MIME parse+build, RFC 2047, base64/QP, HTML→text |
| `rustbird-store` | Parquet/SQLite/message-file storage, encryption, Gloda search, mbox import/export, incremental-sync UID maps |
| `rustbird-proto` | IMAP4rev1 / POP3 / SMTP clients over any `Read+Write` stream |
| `rustbird-calendar` | iCalendar (RFC 5545) parse/build, RRULE expansion, `.ics` calendar storage |
| `rustbird-app` | use-case layer shared by every frontend: account sync (per-account lock), SMTP send / draft / outbox, Gmail provisioning |
| `rustbird-cli` | the `rustbird` binary: CLI + crossterm TUI |
| `rustbird-media` | shared message media: HTML preparation, remote images, PDF preview/stamping, saved signatures |
| `rustbird-gui` | the `rustbird-gui` binary: functional-parity desktop GUI (mail and calendar views, compose/event/account/address-book dialogs) |
| `rustbird-design` | the `rustbird-design` binary: Thunderbird design-parity GPUI desktop app |
| `rustbird-mcp` | MCP server: read-only mail/calendar tools over stdio or loopback HTTP |

## License

MPL-2.0 — see [LICENSE](LICENSE); every Rust source file carries the MPL Exhibit A notice. Mail-engine behaviour modelled on Mozilla Thunderbird's `mailnews/` subsystems (also MPL-2.0) is credited in each file's header and listed in [NOTICE](NOTICE).

Rustbird is not affiliated with or endorsed by Mozilla; "Thunderbird" is a trademark of the Mozilla Foundation.
