# Benchmarks

`bench/bench.py` compares Rustbird with Thunderbird the same way for both,
from outside the app: same generated mailbox, own throw-away profile,
warm caches, median of N runs. Modelled on
[RSCode's benchmark](https://github.com/rokartur/rscode#benchmark).

```sh
./scripts/build-app.sh                     # release Rustbird.app
python3 bench/bench.py                     # Rustbird vs Thunderbird, 5 runs, 90 s each (~20 min)
python3 bench/bench.py --quick             # 3 runs, 20 s each — smoke test
python3 bench/bench.py --apps rustbird --check   # Rustbird only, fail on bench/budgets.json
```

Options: `--messages N` (Inbox size, default 5000), `--runs`, `--idle-from`,
`--idle-seconds`, `--rustbird-app PATH`, `--thunderbird-app PATH`
(default: `/Applications`, `~/Applications`, then a mounted
`/Volumes/Thunderbird` DMG), `--build` (runs `scripts/build-app.sh` first).

Results go to `bench/results/<timestamp>.md` (table + raw samples),
`.json` (every sample) and `bench/results/latest.md`.

## What is measured

The process tree is the launched process plus all descendants (for
Thunderbird: GPU helper, crash helper, content processes). It is sampled
every 250 ms with `proc_pid_rusage(RUSAGE_INFO_V4)` from launch to the end
of the idle window. CPU and disk counters of processes that exit are kept.

| Metric | Definition |
|---|---|
| Window with the Inbox | launch → first on-screen, normal-layer window (≥ 200×200) owned by the launched process |
| Ready (CPU settled) | launch → start of the first 2 s after the window in which the tree used < 10 % of a core in every 0.5 s slice |
| CPU time until ready | user + system CPU of the tree at "ready" |
| Memory when ready (footprint) | tree footprint at "ready" |
| Peak memory (footprint) | largest per-scan tree sum of `phys_footprint` — what Activity Monitor shows as Memory |
| Peak memory (RSS) | largest tree sum of resident size; shared pages count once per process, so this overstates multi-process apps |
| Memory at 90 s | tree footprint at the end of the idle window |
| Memory at 90 s (RSS) | tree RSS at the end of the idle window |
| Idle CPU, 60–90 s | tree CPU over the idle window, % of one core |
| Disk written by 90 s | bytes the tree wrote to disk (indexes, caches, session files) |
| Processes (peak) | most processes alive in the tree at once |
| Quit | quit Apple event sent **to that pid only** → every tree process gone |
| App bundle / executable | `du` of the `.app`; size of the main executable (and stripped, for Rustbird) |
| Profile on disk | profile size after all runs (Thunderbird: mbox + `.msf` + Gloda/global DB; Rustbird: Maildir) |

## Setup and fairness

- Dataset: a deterministic mbox (seeded, corpus v2) of 5,000 complex messages
  over two years: plain text (incl. base64/quoted-printable bodies), long
  quoted-thread text, multipart/alternative with HTML, multipart/mixed with
  1–3 attachments (PDF/PNG/ZIP/CSV/log/text, 2 KB–250 KB, ~5 % large), and
  nested mixed/alternative — with RFC 2047 encoded-word/unicode and folded
  headers, varied date timezones, Cc/Reply-To/References/List-Id headers.
  Thunderbird gets it as `Local Folders/Inbox`; Rustbird gets the same file
  through `rustbird import-mbox` into its Maildir. The report header and
  JSON record the corpus composition (counts per kind, attachment bytes).
- Thunderbird: `-no-remote -profile <bench profile>` (a copy you already
  have open is never touched; quit is sent by pid, never by bundle id),
  Local Folders only, updates/telemetry/start page/default-client check
  off, opening on the Inbox. Global search (Gloda) indexing stays on, as
  shipped.
- Rustbird: `--profile <bench profile>`, opening on the Inbox.
- One unmeasured warm-up per app (Thunderbird builds its `.msf` index
  there), then runs alternate between apps with 2 s between them.
- The window helper (`bench/helper.swift`, compiled on first use) is
  long-lived, so its start-up never falls inside a measurement.

Caveats: warm runs only (no `purge`); other apps running on the machine
add noise — the report records the 1-minute load average. Thunderbird
running from a mounted DMG reads its code from the disk image.

## Budgets

`bench/budgets.json` holds upper limits for Rustbird (seconds, MiB, % of a
core); `--check` exits non-zero when a median exceeds one.
