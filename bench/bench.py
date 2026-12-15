#!/usr/bin/env python3
"""Rustbird vs Thunderbird desktop benchmark (macOS).

Every app is measured the same way, from outside: it is launched on an
identical generated mailbox in its own throw-away profile, and the whole
process tree (the launched process plus every descendant) is sampled
with proc_pid_rusage every 250 ms until the end of the idle window.

Per run:
  window      launch -> first on-screen normal window of the launched process
  ready       launch -> start of the first 2 s after the window during which
              the tree used < 10 % of a core in every 0.5 s slice
  cpu_ready   CPU time (user+system) of the tree at "ready"
  peak_fp     largest tree sum of phys_footprint (Activity Monitor "Memory")
  peak_rss    largest tree sum of resident size (shared pages counted per process)
  fp_end      tree footprint at the end of the idle window (default 90 s)
  idle_cpu    tree CPU from IDLE_FROM to IDLE_FROM+IDLE_SECONDS, % of one core
  written     bytes written to disk by the tree by the end of the idle window
  procs       peak number of processes in the tree
  quit        quit Apple event (to that pid only) -> every tree process gone

Static: app bundle size, main executable size (and stripped size for Rustbird).

Runs are warm: one unmeasured warm-up per app (which also lets Thunderbird
build its .msf index), then measured runs alternating between apps.
Reports medians with raw samples. Python 3 stdlib only; needs swiftc.
"""

import argparse
import ctypes
import ctypes.util
import datetime
import json
import os
import platform
import queue
import base64
import quopri
import urllib.parse
import random
import shutil
import signal
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BENCH = ROOT / "bench"
BUILD = BENCH / ".build"

# ------------------------------------------------------------------ libproc
_libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)
_libproc = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
RUSAGE_INFO_V4 = 4


class _Timebase(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]


_tb = _Timebase()
_libc.mach_timebase_info(ctypes.byref(_tb))
# ri_user_time / ri_system_time are in mach absolute time units.
TICKS_TO_NS = _tb.numer / _tb.denom

# rusage_info_v4: 16-byte uuid followed by 37 uint64 fields.
_RU = ctypes.c_uint64 * 64
RI_USER, RI_SYS, RI_RSS, RI_FOOTPRINT, RI_DISK_WRITTEN = 2, 3, 8, 9, 19


def rusage(pid):
    """(cpu_ns, footprint_bytes, rss_bytes, disk_written_bytes) or None."""
    buf = _RU()
    if _libproc.proc_pid_rusage(ctypes.c_int(pid), RUSAGE_INFO_V4, ctypes.byref(buf)) != 0:
        return None
    cpu = (buf[RI_USER] + buf[RI_SYS]) * TICKS_TO_NS
    return cpu, buf[RI_FOOTPRINT], buf[RI_RSS], buf[RI_DISK_WRITTEN]


def children(pid):
    buf = (ctypes.c_int * 4096)()
    n = _libproc.proc_listchildpids(ctypes.c_int(pid), buf, ctypes.sizeof(buf))
    return [buf[i] for i in range(max(n, 0)) if buf[i] > 0]


def tree(pid):
    out, todo = [], [pid]
    while todo:
        p = todo.pop()
        out.append(p)
        todo.extend(children(p))
    return out


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


# ------------------------------------------------------------------ helper
class Helper:
    def __init__(self):
        src = BENCH / "helper.swift"
        exe = BUILD / "bench-helper"
        if not exe.exists() or exe.stat().st_mtime < src.stat().st_mtime:
            BUILD.mkdir(parents=True, exist_ok=True)
            subprocess.run(["swiftc", "-O", "-o", str(exe), str(src)], check=True)
        self.p = subprocess.Popen([str(exe)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1)
        self.replies = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.p.stdout:
            self.replies.put((time.monotonic(), line.strip()))

    def send(self, cmd):
        self.p.stdin.write(cmd + "\n")
        self.p.stdin.flush()

    def close(self):
        self.p.stdin.close()
        self.p.wait(timeout=5)


# ------------------------------------------------------------------ dataset
FIRST = ["Alice", "Bob", "Carol", "Dave", "Erin", "Frank", "Grace", "Heidi", "Ivan", "Judy", "Mallory", "Niaj", "Olivia", "Peggy", "Rupert", "Sybil", "Trent", "Victor", "Walter", "Zoe"]
LAST = ["Johnson", "Smith", "Nowak", "Kowalski", "Garcia", "Müller", "Rossi", "Tanaka", "Silva", "Dubois"]
DOMAINS = ["example.com", "example.org", "lists.example.net", "corp.example", "mail.example.io"]
WORDS = ("project update review draft meeting invoice roadmap release notes budget design sync weekly "
         "report travel plans team offsite customer feedback launch metrics hiring onboarding security "
         "incident retro sprint planning quarterly goals contract proposal agenda follow-up reminder").split()
DOW = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
MON = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]


UNICODE_NAMES = [("José", "García"), ("Björk", "Guðmundsdóttir"), ("Łukasz", "Żółwiki"),
                ("田中", "健"), ("Chloë", "Septembre"), ("Søren", "Kierkegaard")]
UNICODE_WORDS = ["réunion", "café", "Zürich", "naïve", "résumé", "Łódź", "São Paulo", "smörgåsbord", "piñata", "jalapeño"]
TZONES = [(0, "+0000"), (60, "+0100"), (-300, "-0500"), (330, "+0530"), (540, "+0900"), (-480, "-0800")]
PNG_1X1 = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII=")


def _enc_word(word):
    return f"=?utf-8?b?{base64.b64encode(word.encode()).decode()}?="


def _header(name, value):
    """One header as physical lines, folded at spaces beyond 78 cols."""
    lines, cur = [], f"{name}:"
    for w in value.split(" "):
        if len(cur) + 1 + len(w) > 78 and cur != f"{name}:":
            lines.append(cur)
            cur = " " + w
        else:
            cur += " " + w
    lines.append(cur)
    return lines


def _display(name):
    """Display name with non-ASCII words as RFC 2047 encoded-words."""
    return " ".join(_enc_word(w) if not w.isascii() else w for w in name.split(" "))


def _paras(rnd, lo, hi, unicode_p=0.0):
    out = []
    for _ in range(rnd.randint(lo, hi)):
        words = [rnd.choice(WORDS) for _ in range(rnd.randint(15, 60))]
        if rnd.random() < unicode_p:
            words.insert(rnd.randint(0, len(words)), rnd.choice(UNICODE_WORDS))
        out.append(" ".join(words).capitalize() + ".")
    return "\n\n".join(out)


def _html(rnd, i, subj):
    items = "".join(f"<li>{' '.join(rnd.choice(WORDS) for _ in range(6)).capitalize()}</li>" for _ in range(rnd.randint(3, 7)))
    rows = "".join(f"<tr><td>{' '.join(rnd.choice(WORDS) for _ in range(3))}</td><td>{rnd.randint(1, 999)}</td></tr>" for _ in range(rnd.randint(2, 6)))
    note = rnd.choice(UNICODE_WORDS) if rnd.random() < 0.3 else ""
    return (
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>" + subj + "</title>"
        "<style>body{font-family:sans-serif}.x{color:#333}</style></head><body>\n"
        f"<h2>{subj}</h2>\n<p>{' '.join(rnd.choice(WORDS) for _ in range(40)).capitalize()}.</p>\n"
        f"<ul>{items}</ul>\n<table border=\"1\">{rows}</table>\n"
        f"<p>Details: <a href=\"https://example.com/bench/{i}\">report {i}</a> {note}</p>\n"
        f"<p><strong>Action:</strong> {' '.join(rnd.choice(WORDS) for _ in range(10))}.</p>\n</body></html>\n")


def _cte_encode(rnd, text, force_qp=False):
    """Return (cte, encoded_text); quoted-printable when forced or text is non-ASCII."""
    if force_qp or not text.isascii():
        return "quoted-printable", quopri.encodestring(text.encode(), quotetabs=True).decode()
    return "7bit", text


def _attachment(rnd, i, k):
    """Return (content_type, filename, cte, encoded_body, raw_len)."""
    kind = rnd.choice(["pdf", "log", "csv", "png", "zip", "txt"])
    big = rnd.random() < 0.05
    size = rnd.randint(80_000, 250_000) if big else rnd.choice([2_000, 5_000, 12_000, 20_000])
    if kind == "pdf":
        data = b"%PDF-1.4\n" + rnd.randbytes(size) + b"\n%%EOF\n"
        return "application/pdf", f"report-{i}-{k}.pdf", "base64", base64.encodebytes(data).decode(), len(data)
    if kind == "png":
        data = PNG_1X1 + rnd.randbytes(size)
        return "image/png", f"screenshot-{i}-{k}.png", "base64", base64.encodebytes(data).decode(), len(data)
    if kind == "zip":
        data = b"PK\x03\x04" + rnd.randbytes(size)
        return "application/zip", f"archive-{i}-{k}.zip", "base64", base64.encodebytes(data).decode(), len(data)
    if kind == "csv":
        rows = [f"{j},{rnd.randint(0, 10**6)},{rnd.choice(WORDS)},{rnd.randint(0, 99)}.{rnd.randint(0, 99):02d}" for j in range(size // 40)]
        body = "id,value,label,amount\n" + "\n".join(rows) + "\n"
        return "text/csv", f"export-{i}-{k}.csv", None, body, len(body)
    if kind == "log":
        body = "".join(f"2026-11-{(j % 28) + 1:02d} 12:{j % 60:02d}:{(j * 7) % 60:02d} INFO {' '.join(rnd.choice(WORDS) for _ in range(8))}\n" for j in range(size // 110))
        return "text/plain", f"bench-{i}-{k}.log", None, body, len(body.encode())
    body = _paras(rnd, 10, 40)
    return "text/plain", f"notes-{i}-{k}.txt", None, body + "\n", len(body.encode())


def _part(ctype, body, cte=None, params="", disp=None):
    lines = [f"Content-Type: {ctype}" + (f"; {params}" if params else "")]
    if disp:
        lines.append(f"Content-Disposition: {disp}")
    if cte:
        lines.append(f"Content-Transfer-Encoding: {cte}")
    return "\n".join(lines) + "\n\n" + body


def _attach_part(rnd, i, k, stats):
    ctype, fname, cte, body, raw = _attachment(rnd, i, k)
    stats["attachments"] += 1
    stats["attachment_bytes"] += raw
    if rnd.random() < 0.2:  # RFC 2231 filename with UTF-8 + spaces
        disp = f"attachment; filename*=utf-8''{urllib.parse.quote(fname[:-4] + ' café' + fname[-4:], safe='._-')}"
    else:
        disp = f'attachment; filename="{fname}"'
    return _part(ctype, body if body.endswith("\n") else body + "\n", cte, disp=disp)


def make_mbox(path, n, seed=1234):
    """Deterministic complex mbox (corpus v2): n messages over two years mixing
    plain, long quoted text, multipart/alternative (HTML), multipart/mixed with
    attachments, and nested mixed/alternative; encoded-word/unicode/folded
    headers, varied timezones, threading and list headers."""
    rnd = random.Random(seed)
    end = datetime.datetime(2026, 12, 1, 12, 0, tzinfo=datetime.timezone.utc)
    stats = {"version": 2, "messages": n, "plain": 0, "long": 0, "alternative": 0,
             "mixed": 0, "nested": 0, "html_parts": 0, "attachments": 0, "attachment_bytes": 0}
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        for i in range(n):
            stats["encoded_word_headers"] = stats.get("encoded_word_headers", 0)
            if rnd.random() < 0.12:
                first, last = rnd.choice(UNICODE_NAMES)
                stats["encoded_word_headers"] += 1
            else:
                first, last = rnd.choice(FIRST), rnd.choice(LAST)
            addr = f"{first}.{last}".lower().replace("ü", "u").replace("é", "e").replace("ö", "o")
            addr = "".join(c if c.isascii() and (c.isalnum() or c in ".-") else "-" for c in addr) + f"@{rnd.choice(DOMAINS)}"
            when = end - datetime.timedelta(seconds=int((n - i) * (2 * 365 * 86400 / n)) + rnd.randint(0, 3000))
            off, tzlabel = rnd.choice(TZONES)
            local = when + datetime.timedelta(minutes=off)
            subj_words = [rnd.choice(WORDS) for _ in range(rnd.randint(3, 8))]
            subj = " ".join(subj_words).capitalize()
            if rnd.random() < 0.2:
                subj = "Re: " + subj
            if rnd.random() < 0.15:  # unicode subject via encoded-words
                subj = " ".join(subj_words[:2] + [rnd.choice(UNICODE_WORDS)] + subj_words[2:]).capitalize()
                subj = " ".join(_enc_word(w) if not w.isascii() else w for w in subj.split(" "))
                stats["encoded_word_headers"] += 1
            r = rnd.random()
            kind = "plain" if r < 0.35 else "long" if r < 0.55 else "alternative" if r < 0.80 else "mixed" if r < 0.95 else "nested"
            stats[kind] += 1
            from_line = f"From {addr} {DOW[when.weekday()]} {MON[when.month - 1]} {when.day:2d} {when:%H:%M:%S} {when.year}"
            hdr = [from_line]
            hdr += _header("From", f"{_display(first + ' ' + last)} <{addr}>")
            hdr.append("To: Bench User <bench@example.com>")
            if rnd.random() < 0.15:
                hdr += _header("Cc", f"{rnd.choice(FIRST)} {rnd.choice(LAST)} <{rnd.choice(FIRST).lower()}.{rnd.choice(LAST).lower()}@{rnd.choice(DOMAINS)}>")
            hdr += _header("Subject", subj)
            hdr.append(f"Date: {DOW[local.weekday()]}, {local.day:02d} {MON[local.month - 1]} {local.year} {local:%H:%M:%S} {tzlabel}")
            hdr.append(f"Message-ID: <bench-{i}@example.com>")
            if i > 2 and rnd.random() < 0.12:
                hdr.append(f"References: <bench-{i - 2}@example.com> <bench-{i - 1}@example.com>")
                hdr.append(f"In-Reply-To: <bench-{i - 1}@example.com>")
            if rnd.random() < 0.12:
                hdr.append("List-Id: <dev.example.net>")
                hdr.append("List-Unsubscribe: <mailto:list-unsubscribe@example.net>")
            if rnd.random() < 0.05:
                hdr.append("X-Priority: 1 (Highest)")
                hdr.append("Importance: High")
            if rnd.random() < 0.08:
                hdr += _header("Reply-To", f"{_display(first)} <{addr}>")
            hdr.append("MIME-Version: 1.0")
            plain_subj = subj.replace("=?utf-8?b?", "").replace("?=", "") if "=?utf-8?" in subj else subj
            body = _paras(rnd, 1, 6, unicode_p=0.2).replace("\nFrom ", "\n>From ")
            html_subj = plain_subj or subj
            if kind == "plain":
                cte, enc = (("base64", base64.encodebytes(body.encode()).decode()) if rnd.random() < 0.05
                            else _cte_encode(rnd, body))
                hdr.append("Content-Type: text/plain; charset=utf-8")
                hdr.append(f"Content-Transfer-Encoding: {cte}")
                msg = "\n".join(hdr) + "\n\n" + enc + "\n"
            elif kind == "long":
                quoted = "\n".join("> " + ln if ln else ">" for ln in _paras(rnd, 2, 4).split("\n"))
                long_body = (body + "\n\n" + _paras(rnd, 6, 14, unicode_p=0.3) +
                             f"\n\n> On {local:%a}, {first} wrote:\n{quoted}\n-- \n{first} {last}\n").replace("\nFrom ", "\n>From ")
                cte, enc = _cte_encode(rnd, long_body, force_qp=rnd.random() < 0.4)
                hdr.append("Content-Type: text/plain; charset=utf-8")
                hdr.append(f"Content-Transfer-Encoding: {cte}")
                msg = "\n".join(hdr) + "\n\n" + enc + "\n"
            elif kind == "alternative":
                b = f"bench-alt-{i}"
                stats["html_parts"] += 1
                cte, enc_html = _cte_encode(rnd, _html(rnd, i, html_subj))
                hdr.append(f'Content-Type: multipart/alternative; boundary="{b}"')
                msg = "\n".join(hdr) + "\n\n" + (
                    f"--{b}\n" + _part("text/plain; charset=utf-8", body + "\n") + "\n" +
                    f"--{b}\n" + _part("text/html; charset=utf-8", enc_html + ("\n" if not enc_html.endswith("\n") else ""), cte) +
                    f"--{b}--\n")
            elif kind == "mixed":
                b = f"bench-mix-{i}"
                hdr.append(f'Content-Type: multipart/mixed; boundary="{b}"')
                parts = [f"--{b}\n" + _part("text/plain; charset=utf-8", body + "\n")]
                for k in range(rnd.randint(1, 3)):
                    parts.append(f"--{b}\n" + _attach_part(rnd, i, k, stats))
                msg = "\n".join(hdr) + "\n\n" + "\n".join(parts) + f"--{b}--\n"
            else:  # nested: mixed > alternative + attachments
                bo, bi = f"bench-outer-{i}", f"bench-inner-{i}"
                stats["html_parts"] += 1
                cte, enc_html = _cte_encode(rnd, _html(rnd, i, html_subj))
                hdr.append(f'Content-Type: multipart/mixed; boundary="{bo}"')
                inner = (f"--{bi}\n" + _part("text/plain; charset=utf-8", body + "\n") + "\n" +
                         f"--{bi}\n" + _part("text/html; charset=utf-8", enc_html + ("\n" if not enc_html.endswith("\n") else ""), cte) +
                         f"--{bi}--\n")
                parts = [f"--{bo}\n" + _part(f'multipart/alternative; boundary="{bi}"', inner)]
                for k in range(rnd.randint(1, 2)):
                    parts.append(f"--{bo}\n" + _attach_part(rnd, i, k, stats))
                msg = "\n".join(hdr) + "\n\n" + "\n".join(parts) + f"--{bo}--\n"
            f.write(msg + "\n")
    stats["bytes"] = path.stat().st_size
    return stats


# ------------------------------------------------------------------ apps
TB_PREFS = """\
user_pref("app.update.enabled", false);
user_pref("app.update.auto", false);
user_pref("app.update.checkInstallTime", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("datareporting.healthreport.uploadEnabled", false);
user_pref("toolkit.telemetry.enabled", false);
user_pref("mail.shell.checkDefaultClient", false);
user_pref("mail.provider.suppress_dialog_on_startup", true);
user_pref("mailnews.start_page.enabled", false);
user_pref("mail.rights.version", 1);
user_pref("mail.spotlight.firstRunDone", true);
user_pref("extensions.update.enabled", false);
user_pref("app.donation.eoy.version.viewed", 999);
user_pref("mail.account.account1.server", "server1");
user_pref("mail.accountmanager.accounts", "account1");
user_pref("mail.accountmanager.localfoldersserver", "server1");
user_pref("mail.server.server1.directory-rel", "[ProfD]Mail/Local Folders");
user_pref("mail.server.server1.hostname", "Local Folders");
user_pref("mail.server.server1.name", "Local Folders");
user_pref("mail.server.server1.type", "none");
user_pref("mail.server.server1.userName", "nobody");
"""

TB_SESSION = {
    "rev": 0,
    "windows": [{
        "type": "3pane",
        "tabs": {
            "rev": 0,
            "selectedIndex": 0,
            "tabs": [{
                "mode": "mail3PaneTab",
                "state": {"firstTab": True, "folderPaneVisible": True, "messagePaneVisible": True,
                          "folderURI": "mailbox://nobody@Local%20Folders/Inbox"},
                "ext": {},
            }],
        },
    }],
}


def du(path):
    out = subprocess.run(["du", "-sk", str(path)], capture_output=True, text=True).stdout.split()
    return int(out[0]) * 1024 if out else 0


def find_thunderbird():
    for c in ["/Applications/Thunderbird.app", str(Path.home() / "Applications/Thunderbird.app"), "/Volumes/Thunderbird/Thunderbird.app"]:
        if Path(c).exists():
            return Path(c)
    return None


def app_version(app):
    try:
        return subprocess.run(["defaults", "read", str(app / "Contents/Info"), "CFBundleShortVersionString"], capture_output=True, text=True).stdout.strip()
    except Exception:
        return "?"


class App:
    def __init__(self, name, bundle, exe, args, profile):
        self.name, self.bundle, self.exe, self.args, self.profile = name, bundle, exe, args, profile

    def cmd(self):
        return [str(self.exe)] + self.args


def setup_rustbird(bundle, mbox, profiles):
    prof = profiles / "rustbird"
    shutil.rmtree(prof, ignore_errors=True)
    prof.mkdir(parents=True)
    cli = ROOT / "target/release/rustbird"
    if not cli.exists():
        subprocess.run(["cargo", "build", "--release", "-p", "rustbird-cli"], cwd=ROOT, check=True)
    subprocess.run([str(cli), "--profile", str(prof), "import-mbox", str(mbox), "--folder", "Inbox"], check=True, capture_output=True)
    (prof / "settings.json").write_text(json.dumps({
        "mark_read_on_open": True, "confirm_delete": True, "auto_sync_on_startup": False,
        "show_html_default": False, "view": "Mail",
    }))
    exe = bundle / "Contents/MacOS/rustbird-gui"
    return App("Rustbird", bundle, exe, ["--profile", str(prof)], prof)


def setup_thunderbird(bundle, mbox, profiles):
    prof = profiles / "thunderbird"
    shutil.rmtree(prof, ignore_errors=True)
    lf = prof / "Mail/Local Folders"
    lf.mkdir(parents=True)
    shutil.copy(mbox, lf / "Inbox")
    (prof / "user.js").write_text(TB_PREFS)
    (prof / "session.json").write_text(json.dumps(TB_SESSION))
    exe = bundle / "Contents/MacOS/thunderbird"
    return App("Thunderbird", bundle, exe, ["-no-remote", "-profile", str(prof)], prof)


# ------------------------------------------------------------------ one run
def run_once(app, helper, idle_from, idle_seconds, log):
    end_t = idle_from + idle_seconds
    while not helper.replies.empty():
        helper.replies.get_nowait()
    t0 = time.monotonic()
    proc = subprocess.Popen(app.cmd(), stdout=log, stderr=log, stdin=subprocess.DEVNULL)
    pid = proc.pid
    helper.send(f"window {pid} 60")
    window_t = None
    known = {}  # pid -> last rusage, kept after exit so CPU/disk of short-lived children count
    samples = []  # (t, cpu_ns, fp, rss, written, nprocs)
    next_t = t0
    while True:
        now = time.monotonic()
        t = now - t0
        pids = tree(pid) if proc.poll() is None else []
        fp = rss = 0
        live = 0
        for p in pids:
            r = rusage(p)
            if r:
                known[p] = r
                fp += r[1]
                rss += r[2]
                live += 1
        cpu = sum(v[0] for v in known.values())
        written = sum(v[3] for v in known.values())
        samples.append((t, cpu, fp, rss, written, live))
        if window_t is None:
            try:
                ts, msg = helper.replies.get_nowait()
                window_t = (ts - t0) if msg == "window" else float("nan")
            except queue.Empty:
                pass
        if proc.poll() is not None:
            raise RuntimeError(f"{app.name} exited early (code {proc.returncode})")
        if t >= end_t and window_t is not None:
            break
        next_t += 0.25
        time.sleep(max(0.0, next_t - time.monotonic()))

    # ready: first t >= window where every 0.5 s slice of the next 2 s is < 10 % of a core
    ready_t, cpu_ready, fp_ready = None, None, None
    for i, (ti, *_rest) in enumerate(samples):
        if window_t is None or ti < window_t or ti + 2.0 > samples[-1][0]:
            continue
        ok = True
        j = i
        while samples[j][0] < ti + 2.0 - 1e-6:
            k = j
            while k < len(samples) - 1 and samples[k][0] < samples[j][0] + 0.5 - 1e-6:
                k += 1
            dt = samples[k][0] - samples[j][0]
            if dt <= 0 or (samples[k][1] - samples[j][1]) / 1e9 / dt >= 0.10:
                ok = False
                break
            j = k
        if ok:
            ready_t, cpu_ready, fp_ready = ti, samples[i][1] / 1e9, samples[i][2] / 2**20
            break

    def at(tq):
        return min(samples, key=lambda s: abs(s[0] - tq))

    s_from, s_end = at(idle_from), samples[-1]
    idle_cpu = (s_end[1] - s_from[1]) / 1e9 / max(s_end[0] - s_from[0], 1e-6) * 100

    # quit: Apple event to this pid only, then wait for the whole tree to go.
    pids = tree(pid)
    q0 = time.monotonic()
    helper.send(f"quit {pid}")
    quit_t = None
    while time.monotonic() - q0 < 30:
        proc.poll()
        if proc.returncode is not None and not any(alive(p) for p in pids if p != pid):
            quit_t = time.monotonic() - q0
            break
        time.sleep(0.005)
    if quit_t is None:
        for p in pids:
            try:
                os.kill(p, signal.SIGKILL)
            except ProcessLookupError:
                pass
        proc.wait()
    try:
        helper.replies.get(timeout=2)
    except queue.Empty:
        pass

    return {
        "window": window_t,
        "ready": ready_t,
        "cpu_ready": cpu_ready,
        "fp_ready": fp_ready,
        "peak_fp": max(s[2] for s in samples) / 2**20,
        "peak_rss": max(s[3] for s in samples) / 2**20,
        "fp_end": s_end[2] / 2**20,
        "rss_end": s_end[3] / 2**20,
        "idle_cpu": idle_cpu,
        "written": s_end[4] / 2**20,
        "procs": max(s[5] for s in samples),
        "quit": quit_t,
    }


# ------------------------------------------------------------------ report
METRICS = [
    ("window", "Window with the Inbox", "s", 2),
    ("ready", "Ready (CPU settled)", "s", 2),
    ("cpu_ready", "CPU time until ready", "s", 2),
    ("fp_ready", "Memory when ready (footprint, all processes)", "MiB", 0),
    ("peak_fp", "Peak memory (footprint, all processes)", "MiB", 0),
    ("peak_rss", "Peak memory (RSS, all processes)", "MiB", 0),
    ("fp_end", "Memory at {end} s (footprint, all processes)", "MiB", 0),
    ("rss_end", "Memory at {end} s (RSS, all processes)", "MiB", 0),
    ("idle_cpu", "Idle CPU, {idle_from}–{end} s after launch", "% of a core", 1),
    ("written", "Disk written by {end} s", "MiB", 1),
    ("procs", "Processes (peak)", "", 0),
    ("quit", "Quit", "s", 2),
]


def med(vals):
    v = [x for x in vals if x is not None and x == x]
    return statistics.median(v) if v else None


def fmt(v, unit, dec):
    if v is None:
        return "n/a"
    s = f"{v:.{dec}f}"
    if unit == "% of a core":
        return f"{s} %"
    return f"{s} {unit}".strip()


def fmt_bytes(n):
    return f"{n / 2**20:.1f} MiB"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--apps", default="rustbird,thunderbird", help="comma list: rustbird, thunderbird")
    ap.add_argument("--runs", type=int, default=5)
    ap.add_argument("--messages", type=int, default=5000, help="messages in the generated Inbox")
    ap.add_argument("--idle-from", type=float, default=60)
    ap.add_argument("--idle-seconds", type=float, default=30)
    ap.add_argument("--quick", action="store_true", help="3 runs, idle window 10–20 s (smoke test)")
    ap.add_argument("--rustbird-app", default=str(ROOT / "target/release/Rustbird.app"))
    ap.add_argument("--thunderbird-app", default=None)
    ap.add_argument("--build", action="store_true", help="run scripts/build-app.sh first")
    ap.add_argument("--check", action="store_true", help="fail if Rustbird exceeds bench/budgets.json")
    ap.add_argument("--out", default=str(BENCH / "results"))
    a = ap.parse_args()
    if a.quick:
        a.runs, a.idle_from, a.idle_seconds = 3, 10, 10
    end = int(a.idle_from + a.idle_seconds)
    if platform.system() != "Darwin":
        sys.exit("macOS only")

    if a.build:
        subprocess.run([str(ROOT / "scripts/build-app.sh")], check=True)
    data = BUILD / "data"
    data.mkdir(parents=True, exist_ok=True)
    mbox = data / f"inbox-{a.messages}-v2.mbox"
    sidecar = data / f"inbox-{a.messages}-v2.corpus.json"
    if not mbox.exists():
        print(f"generating {a.messages} complex messages -> {mbox}")
        corpus = make_mbox(mbox, a.messages)
        sidecar.write_text(json.dumps(corpus))
    elif sidecar.exists():
        corpus = json.loads(sidecar.read_text())
    else:
        corpus = {"version": 2, "messages": a.messages, "bytes": mbox.stat().st_size}
    profiles = BUILD / "profiles"

    apps = []
    for name in [x.strip().lower() for x in a.apps.split(",") if x.strip()]:
        if name == "rustbird":
            b = Path(a.rustbird_app)
            if not b.exists():
                sys.exit(f"{b} not found (run with --build)")
            # Benchmark a snapshot so a rebuild during the run can't mix binaries.
            snap = BUILD / "apps" / "Rustbird.app"
            shutil.rmtree(snap, ignore_errors=True)
            snap.parent.mkdir(parents=True, exist_ok=True)
            subprocess.run(["ditto", str(b), str(snap)], check=True)
            print(f"snapshot {b} -> {snap}")
            apps.append(setup_rustbird(snap, mbox, profiles))
        elif name == "thunderbird":
            b = Path(a.thunderbird_app) if a.thunderbird_app else find_thunderbird()
            if not b or not b.exists():
                sys.exit("Thunderbird.app not found (pass --thunderbird-app)")
            apps.append(setup_thunderbird(b, mbox, profiles))
        else:
            sys.exit(f"unknown app {name}")

    helper = Helper()
    logs = BUILD / "logs"
    logs.mkdir(parents=True, exist_ok=True)
    results = {app.name: [] for app in apps}
    try:
        for rnd in range(a.runs + 1):
            for app in apps:
                label = "warm-up" if rnd == 0 else f"run {rnd}/{a.runs}"
                print(f"[{label}] {app.name} …", flush=True)
                r = None
                for attempt in range(3):
                    try:
                        with open(logs / f"{app.name.lower()}.log", "a") as log:
                            r = run_once(app, helper, a.idle_from, a.idle_seconds, log)
                        break
                    except RuntimeError as e:
                        # e.g. the bench window was quit from outside; retry the run.
                        print(f"   {e} — retrying ({attempt + 1}/2)", flush=True)
                        time.sleep(3)
                if r is None:
                    print(f"   giving up on this {app.name} run", flush=True)
                    continue
                print("   " + "  ".join(f"{k}={v:.2f}" if isinstance(v, float) else f"{k}={v}" for k, v in r.items()), flush=True)
                if rnd > 0:
                    results[app.name].append(r)
                time.sleep(2)
    finally:
        helper.close()

    # static sizes
    sizes = {}
    for app in apps:
        exe = app.exe.stat().st_size
        xul = app.exe.parent / "XUL"  # Thunderbird's launcher is tiny; its code lives in XUL
        if xul.exists():
            exe += xul.stat().st_size
        s = {"bundle": du(app.bundle), "exe": exe, "profile": du(app.profile)}
        if app.name == "Rustbird":
            tmp = BUILD / "stripped"
            shutil.copy(app.exe, tmp)
            subprocess.run(["strip", "-x", str(tmp)], capture_output=True)
            if tmp.stat().st_size < exe:
                s["stripped"] = tmp.stat().st_size
        sizes[app.name] = s

    # markdown
    names = [app.name for app in apps]
    versions = {app.name: app_version(app.bundle) for app in apps}
    commit = subprocess.run(["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, capture_output=True, text=True).stdout.strip()
    dirty = subprocess.run(["git", "status", "--porcelain"], cwd=ROOT, capture_output=True, text=True).stdout.strip()
    chip = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True).stdout.strip()
    mem = int(subprocess.run(["sysctl", "-n", "hw.memsize"], capture_output=True, text=True).stdout.strip()) // 2**30
    macos = platform.mac_ver()[0]
    load = os.getloadavg()[0]
    head = ["Metric"] + [f"{n} {('@ ' + commit + ('+dirty' if dirty else '')) if n == 'Rustbird' else versions[n]}" for n in names]
    lines = [
        f"# Benchmark — {datetime.date.today().isoformat()}",
        "",
        f"Opening a generated Inbox of {a.messages:,} complex messages ({fmt_bytes(mbox.stat().st_size)} mbox; corpus v2: "
        f"{corpus.get('plain', 0):,} plain, {corpus.get('long', 0):,} long quoted-text, {corpus.get('html_parts', 0):,} HTML parts, "
        f"{corpus.get('attachments', 0):,} attachments ({fmt_bytes(corpus.get('attachment_bytes', 0))}), "
        f"{corpus.get('mixed', 0) + corpus.get('nested', 0):,} mixed/nested multipart) with warm caches, "
        f"median of {a.runs} runs (after one warm-up per app, runs alternating). "
        f"{chip}, {mem} GB, macOS {macos}; 1-minute load at the end {load:.1f}.",
        "",
        "| " + " | ".join(head) + " |",
        "|" + "---|" * len(head),
    ]
    medians = {}
    for key, label, unit, dec in METRICS:
        label = label.format(end=end, idle_from=int(a.idle_from))
        vals = {n: med([r[key] for r in results[n]]) for n in names}
        medians[key] = vals
        present = [v for v in vals.values() if v is not None]
        best = min(present) if present and len(names) > 1 else None
        row = [label]
        for n in names:
            cell = fmt(vals[n], unit, dec)
            if best is not None and vals[n] is not None and round(vals[n], dec) == round(best, dec):
                cell = f"**{cell}**"
            row.append(cell)
        lines.append("| " + " | ".join(row) + " |")
    for key, label in [("bundle", "App bundle on disk"), ("exe", "Main executable (Thunderbird: + XUL)"), ("stripped", "Main executable, stripped"), ("profile", "Profile on disk after the runs")]:
        vals = {n: sizes[n].get(key) for n in names}
        if all(v is None for v in vals.values()):
            continue
        present = [v for v in vals.values() if v is not None]
        best = min(present) if len(present) > 1 else None
        row = [label]
        for n in names:
            v = vals[n]
            cell = "—" if v is None else fmt_bytes(v)
            if best is not None and v == best:
                cell = f"**{cell}**"
            row.append(cell)
        lines.append("| " + " | ".join(row) + " |")
    lines += ["", "## Raw samples (run order)", ""]
    for key, label, unit, dec in METRICS:
        label = label.format(end=end, idle_from=int(a.idle_from))
        parts = []
        for n in names:
            vs = ", ".join("n/a" if r[key] is None else f"{r[key]:.{dec}f}" for r in results[n])
            parts.append(f"{n} = {vs}")
        lines.append(f"- {label} ({unit}): " + "; ".join(parts))
    lines += ["", "Method: `bench/bench.py` (see `bench/README.md`). Thunderbird runs in its own profile with `-no-remote`, "
              "updates/telemetry/start page off, Local Folders only; Rustbird runs with `--profile` on the same messages "
              "imported into Maildir."]
    md = "\n".join(lines) + "\n"

    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    stamp = datetime.datetime.now().strftime("%Y-%m-%d-%H%M")
    (out / f"{stamp}.md").write_text(md)
    (out / f"{stamp}.json").write_text(json.dumps({"results": results, "sizes": sizes, "versions": versions, "commit": commit,
                                                    "messages": a.messages, "corpus": corpus, "idle_from": a.idle_from, "idle_seconds": a.idle_seconds}, indent=2))
    (out / "latest.md").write_text(md)
    print("\n" + md)
    print(f"wrote {out / (stamp + '.md')}")

    if a.check and "Rustbird" in names:
        budgets = json.loads((BENCH / "budgets.json").read_text())
        fails = []
        for key, limit in budgets.items():
            v = sizes["Rustbird"].get(key) / 2**20 if key in sizes["Rustbird"] else medians.get(key, {}).get("Rustbird")
            if v is None or v > limit:
                fails.append(f"{key}: {v} > {limit}")
        if fails:
            print("BUDGET FAIL:\n  " + "\n  ".join(fails))
            sys.exit(1)
        print("budgets OK")


if __name__ == "__main__":
    main()
