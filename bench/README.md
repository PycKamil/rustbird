# Benchmarks

`bench/bench.py` compares Rustbird with Thunderbird the same way for both,
from outside the app: same generated mailbox, own throw-away profile,
warm caches, median of N runs. Modelled on
[RSCode's benchmark](https://github.com/rokartur/rscode#benchmark).
It runs on macOS and Windows.

```sh
# macOS
./scripts/build-app.sh                     # release Rustbird.app
python3 bench/bench.py                     # Rustbird vs Thunderbird, 5 runs, 60-90 s (~20 min)
python3 bench/bench.py --quick             # 3 runs, 10-20 s - smoke test
python3 bench/bench.py --apps rustbird --check   # Rustbird only, fail on bench/budgets.json

# Windows (PowerShell or cmd)
cargo build --release -p rustbird-design
py bench\bench.py --rustbird-app target\release\rustbird-design.exe
```

Options: `--messages N` (Inbox size, default 5000), `--runs`, `--idle-from`,
`--idle-seconds`, `--rustbird-app PATH`, `--thunderbird-app PATH`,
`--build` (builds the release app first). Defaults: macOS uses
`target/release/Rustbird.app` (functional-parity GUI) and looks for
Thunderbird in `/Applications`, `~/Applications`, then a mounted
`/Volumes/Thunderbird` DMG; Windows uses `target/release/rustbird-design.exe`
(the Thunderbird design-parity release app) and
`%ProgramFiles%\Mozilla Thunderbird\thunderbird.exe`.

Results go to `bench/results/<timestamp>.md` (table + raw samples),
`.json` (every sample) and `bench/results/latest.md`.

## What is measured

The process tree is the launched process plus all descendants (for
Thunderbird: GPU helper, crash helper, content processes). It is sampled
every 250 ms from launch to the end of the idle window. CPU and disk
counters of processes that exit are kept.

- **macOS:** `proc_pid_rusage(RUSAGE_INFO_V4)` for CPU, `phys_footprint`
  (Activity Monitor "Memory"), resident size and disk bytes written.
- **Windows:** `GetProcessTimes`, `GetProcessMemoryInfo` (commit private
  memory and working-set RSS) and `GetProcessIoCounters` (bytes written),
  keeping process handles open so exit-time counters are still read.
  Windows has no `phys_footprint`, so its memory column is private memory
  instead of footprint.

| Metric | Definition |
|---|---|
| Window with the Inbox | launch -> first on-screen normal-layer window (= 200x200 on macOS; visible, unowned top-level window = 200x200 on Windows) owned by the launched process |
| Ready (CPU settled) | launch -> start of the first 2 s after the window in which the tree used < 10 % of a core in every 0.5 s slice |
| CPU time until ready | user + system CPU of the tree at "ready" |
| Memory when ready (footprint / private) | tree footprint (macOS) or private memory (Windows) at "ready" |
| Peak memory (footprint / private) | largest per-scan tree sum of `phys_footprint` (macOS: what Activity Monitor shows as Memory) or committed private memory (Windows) |
| Peak memory (RSS) | largest tree sum of resident size / working set; shared pages count once per process, so this overstates multi-process apps |
| Memory at idle end | tree footprint/private memory at the end of the idle window |
| Memory at idle end (RSS) | tree RSS at the end of the idle window |
| Idle CPU, 60-90 s | tree CPU over the idle window, % of one core |
| Disk written by idle end | bytes the tree wrote (indexes, caches, session files; Windows process I/O write bytes) |
| Processes (peak) | most processes alive in the tree at once |
| Quit | quit Apple event (macOS) or `WM_CLOSE` to the launched window (Windows), sent **to that pid only** -> every tree process gone |
| App bundle / executable | `du` of the `.app` or Windows install folder; size of the main executable (Thunderbird: + `XUL`/`xul.dll`; stripped size for Rustbird on macOS) |
| Profile on disk | profile size after all runs (Thunderbird: mbox + `.msf` + Gloda/global DB; Rustbird: encrypted Parquet store + Gloda DB) |

## Setup and fairness

- Dataset: a deterministic mbox (seeded, corpus v2) of 5,000 complex messages
  over two years: plain text (incl. base64/quoted-printable bodies), long
  quoted-thread text, multipart/alternative with HTML, multipart/mixed with
  1-3 attachments (PDF/PNG/ZIP/CSV/log/text, 2 KB-250 KB, ~5 % large), and
  nested mixed/alternative - with RFC 2047 encoded-word/unicode and folded
  headers, varied date timezones, Cc/Reply-To/References/List-Id headers.
  Thunderbird gets it as `Local Folders/Inbox`; Rustbird gets the same file
  through `rustbird import-mbox` into its encrypted Parquet store. The report
  header and JSON record the corpus composition (counts per kind, attachment
  bytes).
- Thunderbird: `-no-remote -profile <bench profile>` (a copy you already
  have open is never touched; quit is sent by pid, never by bundle id),
  Local Folders only, updates/telemetry/start page/default-client check
  off, opening on the Inbox. Global search (Gloda) indexing stays on, as
  shipped.
- Rustbird: `--profile <bench profile>`, opening on the Inbox. The run sets
  `RUSTBIRD_THUNDERBIRD_DIR` to an empty directory so a fresh benchmark
  profile cannot auto-import a real Thunderbird profile on the host machine
  (its mail or credentials).
- One unmeasured warm-up per app (Thunderbird builds its `.msf` index
  there, Rustbird creates its key/ACLs and Gloda index), then runs alternate
  between apps with 2 s between them.
- The macOS window helper (`bench/helper.swift`, compiled on first use) is
  long-lived, so its start-up never falls inside a measurement. On Windows
  the same window/quit commands use Win32 APIs directly in the Python
  process.

Caveats: warm runs only (no `purge`); other apps running on the machine
add noise - the report records system load at the end. Thunderbird
running from a mounted DMG reads its code from the disk image. Windows
process virtual-memory counters are not directly comparable one-to-one
with macOS `phys_footprint`; RSS is included alongside.

## Interactive scenarios (Windows)

`bench/aspects.py` is the broader interactive counterpart to the startup
benchmark, in the spirit of scenario-based mail-client benchmarks such as
Hyperbox's: instead of only launching on an Inbox, it drives both apps from
outside and measures many aspects on the same generated 5,000-message Inbox
plus a 500-message Archive folder.

```powershell
py -m pip install pyautogui mss numpy      # once
cargo build --release -p rustbird-design
py bench\aspects.py                        # warm-up + measured suite + 45 s soak per app (Mbox test profile)
py bench\aspects.py --rustbird-storage sqlite # test SQLite storage instead
py bench\aspects.py --soak-seconds 0       # scenarios only
```

Both `bench.py` and `aspects.py` accept `--rustbird-storage FORMAT` (`mbox` default - Thunderbird's own mail-store format - plus `sqlite`, `parquet-zeroduck` (legacy alias `parquet-duckdb`), `folder`, `cas`) and seed the throw-away Rustbird test profile directly through the store library in that format through a benchmark-only fixture helper; the Rustbird app itself stays GUI-only and no Rustbird CLI is invoked. `bench\.build\profiles\rustbird\settings.json` records the matching `storage_format` so the desktop app opens the same format.

It writes `bench/results/aspects-<timestamp>.md`, `.json` and
`latest-aspects.md`. Dependencies are only for the test driver; neither app
is modified.

Scenarios: `open-plain`, `open-html`, `open-attach` (message types from the
corpus), `read-20` (20 consecutive Down presses), `search` (typing `invoice`
in quick filter), `folders` (Inbox -> Archive -> Inbox), `tabs` (Address
Book, Calendar, Tasks, Settings), `reply-compose` (Reply opens a compose
window, then closes), `scroll` (19 wheel steps), `resize` (shrink/restore),
`idle` (10 s) and `rest` (15 s after the suite), plus repeated read/rest
soak cycles.

- **Latency:** input event -> first captured screen change with `mss`; the
  capture cadence is about one display refresh (~16 ms), so sub-frame
  differences are not resolved. `reply-compose` measures new-window mapped
  time; `resize` measures relayout time until CPU activity settles.
- **CPU / memory:** the app process tree is sampled every 50 ms with the
  same Win32 counters as `bench/bench.py` (private bytes and working-set
  RSS); per-scenario values are CPU seconds, private memory start/peak/end.
- **Isolation and fairness:** each app gets a fresh profile from the same
  generated mailboxes and `RUSTBIRD_THUNDERBIRD_DIR` points at an empty
  directory so Rustbird cannot import the host's Thunderbird mail or
  credentials. Thunderbird gets a synthetic local identity (and a synthetic
  Archive mbox) so Reply opens a compose window; its one-time default-app
  prompt is dismissed during the unmeasured warm-up. Both windows are placed
  at the same 1500x920 position; app-specific UI coordinates are in
  `LAYOUT`. No real profile is used or modified.
- **Limits:** offline only - no IMAP/SMTP network sync, real mail, themes
  or installers are benchmarked here. Thunderbird and Rustbird use different
  rendering stacks (Gecko vs GPUI), so screen-change latency includes each
  UI's repaint path. Windows-only; the startup benchmark remains
  cross-platform.

## Hyperbox comparison (Windows)

The same Win32/mss sampler was also used to measure the official Hyperbox
0.1.72 Windows release in its isolated `--demo` mode (its Windows package does
not ship `hyperbox-bench`, and real mode needs an account server):

```powershell
$env:HYPERBOX_HOME = "$env:TEMP\hb-home"
$env:HYPERBOX_NO_ANALYTICS = "1"
$env:HYPERBOX_DEMO_COPIES = "1"      # 16 demo threads; use 300 for 4,800 threads
& "$env:LOCALAPPDATA\Hyperbox\current\hyperbox.exe" --demo
```

Hyperbox's demo mail is lighter than the generated 5,000-message corpus, so
the comparison is directional. Raw numbers, caveats and the scale memory
sweep are in `bench/results/hyperbox-2026-12-21.md` and `.json`; Rustbird's
same-harness numbers are in `bench/results/aspects-2026-12-21-1236.md`.

## Budgets

`bench/budgets.json` holds upper limits for Rustbird (seconds, MiB, % of a
core); `--check` exits non-zero when a median exceeds one. Budgets exist
for the macOS app; keys a platform does not measure are skipped.
