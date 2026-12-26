#!/usr/bin/env python3
"""Rustbird vs Thunderbird interactive scenario benchmark (Windows).

Runs an unmeasured warm-up, then a measured session per app on the same
generated 5,000-message Inbox (plus a 500-message Archive folder) and measures
many aspects from outside the app:

  idle          idle CPU and private/RSS memory
  open-plain    click a plain-text message -> reading pane repaint
  open-html     click an HTML multipart message -> reading pane repaint
  open-attach   click a message with attachments -> reading pane repaint
  read-20       read 20 messages with Down -> per-message repaint latency
  search        type a query in quick filter -> filtered list repaint
  folders       switch Inbox -> Archive -> Inbox -> list repaint
  tabs          switch to Address Book / Calendar / Tasks / Settings
  reply-compose select a message and open the reply compose window
  scroll        wheel in the message list -> list repaint
  resize        shrink and restore the window -> relayout CPU settle
  rest          idle after the suite (memory retained after use)
  soak          optional repeated read/rest cycles (--soak-seconds)

Interactive latency is input-to-first-screen-change, sampled with mss; the
capture cadence is about one display refresh (~16 ms). CPU/memory is sampled
every 50 ms for the app's process tree with the same Win32 counters as
bench/bench.py. Apps are isolated from host Thunderbird profiles and use
throw-away profiles under bench/.build.

Requires Windows, Python 3 with pyautogui, mss and numpy.
"""

import argparse
import ctypes
import datetime
import json
import math
import os
import platform
import shutil
import statistics
import subprocess
import sys
import threading
import time
from ctypes import wintypes
from pathlib import Path

import mss
import numpy as np
import pyautogui

ROOT = Path(__file__).resolve().parent.parent
BENCH = ROOT / "bench"
BUILD = BENCH / ".build"
sys.path.insert(0, str(BENCH))
import bench  # noqa: E402

if sys.platform != "win32":
    sys.exit("bench/aspects.py is Windows-only (bench/bench.py supports macOS and Windows)")

try:
    ctypes.windll.shcore.SetProcessDpiAwareness(2)
except Exception:
    try:
        ctypes.windll.user32.SetProcessDPIAware()
    except Exception:
        pass

pyautogui.PAUSE = 0.0
pyautogui.FAILSAFE = False

_u = ctypes.windll.user32
_u.SetWindowPos.argtypes = [wintypes.HWND, wintypes.HWND, ctypes.c_int, ctypes.c_int,
                            ctypes.c_int, ctypes.c_int, wintypes.UINT]
_u.SetWindowPos.restype = wintypes.BOOL
_u.ShowWindow.argtypes = [wintypes.HWND, ctypes.c_int]
_u.ShowWindow.restype = wintypes.BOOL
_u.GetWindowRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
_u.GetWindowRect.restype = wintypes.BOOL
_u.SetForegroundWindow.argtypes = [wintypes.HWND]
_u.SetForegroundWindow.restype = wintypes.BOOL
_u.SetCursorPos.argtypes = [ctypes.c_int, ctypes.c_int]
_u.SetCursorPos.restype = wintypes.BOOL
_u.GetCursorPos.argtypes = [ctypes.POINTER(wintypes.POINT)]
_u.GetCursorPos.restype = wintypes.BOOL
_u.mouse_event.argtypes = [wintypes.DWORD, wintypes.DWORD, wintypes.DWORD, wintypes.DWORD, ctypes.c_ulonglong]
_u.mouse_event.restype = None
_u.GetWindowTextLengthW.argtypes = [wintypes.HWND]
_u.GetWindowTextLengthW.restype = ctypes.c_int
_u.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
_u.GetWindowTextW.restype = ctypes.c_int
_u.GetWindow.argtypes = [wintypes.HWND, wintypes.UINT]
_u.GetWindow.restype = wintypes.HWND
_u.IsWindowVisible.argtypes = [wintypes.HWND]
_u.IsWindowVisible.restype = wintypes.BOOL
_u.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
_u.GetWindowThreadProcessId.restype = wintypes.DWORD
_u.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
_u.PostMessageW.restype = wintypes.BOOL

SWP_SHOWWINDOW = 0x0040
HWND_TOPMOST = -1
MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_WHEEL = 0x0002, 0x0004, 0x0800
WM_CLOSE = 0x0010
VK_SHIFT = 0x10
VK_CONTROL = 0x11
VK_MENU = 0x12

WINDOW_RECT = (40, 40, 1500, 920)

# Coordinates are pixels relative to the placed 1500x920 outer window image.
LAYOUT = {
    "Rustbird": {
        "list_region": (255, 190, 690, 710),
        "search_region": (255, 185, 690, 710),
        "reading_region": (960, 90, 530, 790),
        "main_region": (0, 95, 1490, 810),
        "row_x": 450,
        "row_y": lambda i: 205 + 30 * i,
        "folders": {"Inbox": (80, 170), "Archive": (80, 310)},
        "quick_box": (360, 145),
        "quick_open": None,
        "quick_close": None,
        "tabs": [("address-book", "key", "2"), ("calendar", "key", "3"),
                 ("tasks", "key", "4"), ("settings", "key", "5")],
        "mail": ("key", "1"),
        "reply": ("key", "r"),
        "scroll_pos": (600, 500),
    },
    "Thunderbird": {
        "list_region": (337, 105, 380, 770),
        "search_region": (337, 190, 380, 690),
        "reading_region": (720, 95, 760, 760),
        "main_region": (70, 95, 1410, 790),
        "row_x": 450,
        "row_y": lambda i: 149 + 88 * i,
        "folders": {"Inbox": (180, 175), "Archive": (180, 278)},
        "quick_box": (524, 130),
        "quick_open": ("ctrl", "shift", "k"),
        "quick_close": ("ctrl", "shift", "k"),
        "tabs": [("address-book", "click", (35, 84)), ("calendar", "click", (35, 140)),
                 ("tasks", "click", (35, 195)), ("settings", "click", (35, 827))],
        "mail": ("click", (35, 27)),
        "reply": ("ctrl", "r"),
        "scroll_pos": (520, 500),
    },
}

TB_EXTRA_PREFS = """\
user_pref("mail.account.account1.identities", "id1");
user_pref("mail.identity.id1.useremail", "bench@example.com");
user_pref("mail.identity.id1.fullName", "Bench User");
user_pref("mail.identity.id1.smtpServer", "smtp1");
user_pref("mail.identity.id1.valid", true);
user_pref("mail.identity.id1.compose_html", false);
user_pref("mail.identity.id1.fcc", false);
user_pref("mail.smtp.server.smtp1.hostname", "localhost");
user_pref("mail.smtp.server.smtp1.port", 25);
user_pref("mail.smtp.server.smtp1.authMethod", 0);
user_pref("mail.smtp.server.smtp1.socketType", 0);
user_pref("mail.accountmanager.defaultaccount", "account1");
"""


# ------------------------------------------------------------------ Win32 UI
def win_rect(hwnd):
    r = wintypes.RECT()
    _u.GetWindowRect(hwnd, ctypes.byref(r))
    return r.left, r.top, r.right, r.bottom


def win_title(hwnd):
    n = _u.GetWindowTextLengthW(hwnd)
    b = ctypes.create_unicode_buffer(n + 2)
    _u.GetWindowTextW(hwnd, b, n + 2)
    return b.value


def all_windows(pid):
    out = []

    def cb(hwnd, _lparam):
        p = wintypes.DWORD()
        _u.GetWindowThreadProcessId(hwnd, ctypes.byref(p))
        if p.value != pid or not _u.IsWindowVisible(hwnd):
            return True
        r = win_rect(hwnd)
        if r[2] - r[0] > 80 and r[3] - r[1] > 80:
            out.append((hwnd, win_title(hwnd), r, _u.GetWindow(hwnd, 4)))
        return True

    _u.EnumWindows(ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)(cb), 0)
    return out


def client_click(x, y):
    _u.SetCursorPos(int(x), int(y))
    _u.mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0)
    _u.mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0)


def wheel_at(x, y, notches):
    _u.SetCursorPos(int(x), int(y))
    _u.mouse_event(MOUSEEVENTF_WHEEL, 0, 0, int(notches * 120) & 0xFFFFFFFF, 0)


def place_window(hwnd, rect=WINDOW_RECT):
    _u.ShowWindow(hwnd, 9)
    _u.SetWindowPos(hwnd, HWND_TOPMOST, rect[0], rect[1], rect[2], rect[3], SWP_SHOWWINDOW)
    _u.SetForegroundWindow(hwnd)


def dismiss_thunderbird_popup(pid, main_hwnd, timeout=2.0):
    end = time.perf_counter() + timeout
    while time.perf_counter() < end:
        extra = [(h, t, r) for h, t, r, owner in all_windows(pid) if h != main_hwnd]
        if not extra:
            return True
        for _h, title, r in extra:
            if title == "System settings":
                # "Skip Integration" is bottom-right in the dialog.
                client_click(r[2] - 90, r[3] - 40)
                time.sleep(0.35)
            else:
                return False
    return False


def close_windows(pid, timeout=3.0):
    for h, _t, _r, _o in all_windows(pid):
        _u.PostMessageW(h, WM_CLOSE, 0, 0)
    end = time.perf_counter() + timeout
    while time.perf_counter() < end:
        if not all_windows(pid):
            return True
        time.sleep(0.05)
    return False


# ------------------------------------------------------------------ capture
class Screen:
    def __init__(self):
        self.sct = mss.mss()

    def grab(self, win_rect, rel_region):
        x, y, w, h = rel_region
        img = self.sct.grab({"left": win_rect[0] + x, "top": win_rect[1] + y, "width": w, "height": h})
        a = np.frombuffer(img.raw, dtype=np.uint8).reshape(img.height, img.width, 4)
        return a[::2, ::2, :3].copy()

    def diff(self, a, b):
        if a.shape != b.shape:
            return 1.0
        d = np.abs(a.astype(np.int16) - b.astype(np.int16)).max(axis=2)
        return float(np.mean(d > 24))

    def wait_change(self, win_rect, region, baseline, t0, timeout=4.0, threshold=0.004):
        end = t0 + timeout
        while time.perf_counter() < end:
            cur = self.grab(win_rect, region)
            if self.diff(cur, baseline) >= threshold:
                return (time.perf_counter() - t0) * 1000.0
        return None


# ------------------------------------------------------------------ process monitor
class Monitor:
    def __init__(self, proc, interval=0.05):
        self.proc = proc
        self.pid = proc.pid
        self.interval = interval
        self.samples = []  # (t, cpu_ns, private, rss, written, live)
        self.known = {}
        self._lock = threading.Lock()
        self._stop = False
        self._thread = threading.Thread(target=self._run, daemon=True)

    def start(self):
        self._thread.start()
        return self

    def stop(self):
        self._stop = True
        if self._thread.is_alive():
            self._thread.join(timeout=1.0)
        bench.reset_process_sampler()

    def _sample(self):
        pids = bench.tree(self.pid) if self.proc.poll() is None else []
        private = rss = 0
        live = 0
        for p in pids:
            r = bench.rusage(p)
            if r:
                self.known[p] = r
                private += r[1]
                rss += r[2]
                live += 1
        if sys.platform == "win32":
            live_set = set(pids)
            for p, prev in list(self.known.items()):
                if p in live_set:
                    continue
                r = bench.rusage(p)
                if r:
                    self.known[p] = (max(prev[0], r[0]), prev[1], prev[2], max(prev[3], r[3]))
        cpu = sum(v[0] for v in self.known.values())
        written = sum(v[3] for v in self.known.values())
        s = (time.perf_counter(), cpu, private, rss, written, live)
        with self._lock:
            self.samples.append(s)
        return s

    def _run(self):
        while not self._stop:
            self._sample()
            time.sleep(self.interval)

    def mark(self):
        return self._sample()

    def latest(self):
        with self._lock:
            return self.samples[-1] if self.samples else self._sample()

    def at_or_before(self, t):
        with self._lock:
            best = None
            for s in self.samples:
                if s[0] <= t:
                    best = s
                else:
                    break
            return best or (self.samples[0] if self.samples else self._sample())

    def peak_between(self, t0, t1):
        with self._lock:
            vals = [s[2] for s in self.samples if t0 <= s[0] <= t1]
        return max(vals) if vals else self.latest()[2]


def wait_settle(mon, timeout=3.0, quiet=0.10, window=0.35):
    t_start = time.perf_counter()
    while time.perf_counter() - t_start < timeout:
        time.sleep(0.05)
        now = time.perf_counter()
        latest = mon.latest()
        prev = mon.at_or_before(now - window)
        dt = latest[0] - prev[0]
        if dt >= window * 0.6:
            rate = (latest[1] - prev[1]) / 1e9 / dt
            if rate < quiet:
                return (time.perf_counter() - t_start) * 1000.0
    return timeout * 1000.0


def p95(vals):
    vals = sorted(v for v in vals if v is not None)
    if not vals:
        return None
    return vals[min(len(vals) - 1, max(0, math.ceil(0.95 * len(vals)) - 1))]


# ------------------------------------------------------------------ app session
class Session:
    def __init__(self, app, layout, screen, name_suffix=""):
        self.app = app
        self.layout = layout
        self.screen = screen
        self.proc = None
        self.hwnd = None
        self.mon = None
        self.log = None
        self.name_suffix = name_suffix

    def start(self, wait_ready=True):
        logs = BUILD / "logs"
        logs.mkdir(parents=True, exist_ok=True)
        self.log = open(logs / f"aspects-{self.app.name.lower()}{self.name_suffix}.log", "a")
        env = bench.isolated_env() if self.app.name == "Rustbird" else None
        self.proc = subprocess.Popen(self.app.cmd(), stdout=self.log, stderr=self.log,
                                     stdin=subprocess.DEVNULL, env=env)
        self.mon = Monitor(self.proc).start()
        end = time.perf_counter() + 25
        while time.perf_counter() < end:
            hs = bench._win_windows(self.proc.pid)
            if hs:
                self.hwnd = hs[0]
                break
            if self.proc.poll() is not None:
                raise RuntimeError(f"{self.app.name} exited early ({self.proc.returncode})")
            time.sleep(0.05)
        if not self.hwnd:
            raise RuntimeError(f"{self.app.name}: no main window")
        time.sleep(0.6)
        place_window(self.hwnd)
        time.sleep(0.5)
        if self.app.name == "Thunderbird":
            if self.name_suffix == "-warmup":
                # Fresh profile: wait for the one-time default-app integration prompt.
                end = time.perf_counter() + 6.0
                while time.perf_counter() < end:
                    extra = [(h, t, r) for h, t, r, owner in all_windows(self.proc.pid)
                             if h != self.hwnd]
                    if extra:
                        dismiss_thunderbird_popup(self.proc.pid, self.hwnd, timeout=2.0)
                        break
                    time.sleep(0.15)
            else:
                dismiss_thunderbird_popup(self.proc.pid, self.hwnd, timeout=1.0)
        if wait_ready:
            wait_settle(self.mon, timeout=12.0)
        return self

    def rect(self):
        return win_rect(self.hwnd)

    def click_img(self, x, y):
        r = self.rect()
        client_click(r[0] + x, r[1] + y)

    def click_key(self, spec):
        kind = spec[0]
        if kind == "key":
            pyautogui.hotkey("ctrl", spec[1])
        elif kind == "ctrl":
            pyautogui.hotkey(*spec)
        elif kind == "click":
            self.click_img(*spec[1])

    def click_folder(self, folder):
        x, y = self.layout["folders"][folder]
        self.click_img(x, y)

    def click_row(self, idx):
        self.click_img(self.layout["row_x"], self.layout["row_y"](idx))

    def quit(self):
        if self.proc is None:
            return
        close_windows(self.proc.pid, timeout=4.0)
        if self.proc.poll() is None:
            bench.kill_processes(bench.tree(self.proc.pid))
            try:
                self.proc.wait(timeout=3)
            except Exception:
                pass
        if self.mon:
            self.mon.stop()
        if self.log:
            self.log.close()
        self.proc = None
        self.mon = None


def prepare_profiles(args):
    data = BUILD / "data"
    data.mkdir(parents=True, exist_ok=True)
    mbox = data / f"inbox-{args.messages}-v2.mbox"
    sidecar = data / f"inbox-{args.messages}-v2.corpus.json"
    if not mbox.exists():
        print(f"generating {args.messages} complex messages -> {mbox}")
        corpus = bench.make_mbox(mbox, args.messages)
        sidecar.write_text(json.dumps(corpus))
    elif sidecar.exists():
        corpus = json.loads(sidecar.read_text())
    else:
        corpus = {"version": 2, "messages": args.messages, "bytes": mbox.stat().st_size}
    archive = data / "archive-500-v2.mbox"
    if not archive.exists():
        bench.make_mbox(archive, 500, seed=4321)

    rb_path = Path(args.rustbird_app) if args.rustbird_app else ROOT / "target/release/rustbird-design.exe"
    if rb_path.is_dir():
        rb_path = rb_path / "rustbird.exe"
    if not rb_path.exists():
        sys.exit(f"{rb_path} not found")
    tb_path = Path(args.thunderbird_app) if args.thunderbird_app else bench.find_thunderbird()
    if not tb_path or not tb_path.exists():
        sys.exit("Thunderbird not found (pass --thunderbird-app)")
    profiles = BUILD / "profiles"
    storage_format = getattr(args, "rustbird_storage", "mbox") or "mbox"
    rb = bench.setup_rustbird(rb_path, mbox, profiles, storage_format=storage_format)
    bench.seed_rustbird(rb.profile, [("Archive", archive)], storage_format)
    tb = bench.setup_thunderbird(tb_path, mbox, profiles)
    with open(tb.profile / "user.js", "a", encoding="utf-8") as f:
        f.write(TB_EXTRA_PREFS)
    shutil.copy(archive, tb.profile / "Mail" / "Local Folders" / "Archive")
    return rb, tb, mbox, corpus


def session_warmup(app, layout, screen):
    print(f"warm-up {app.name} ...", flush=True)
    s = Session(app, layout, screen, "-warmup").start()
    try:
        if app.name == "Rustbird":
            s.click_folder("Archive")
            wait_settle(s.mon, 4.0)
            s.click_folder("Inbox")
            wait_settle(s.mon)
            s.click_row(2)
            wait_settle(s.mon)
            s.click_img(*layout["quick_box"])
            pyautogui.write("invoice", interval=0)
            wait_settle(s.mon, 4.0)
            pyautogui.hotkey("ctrl", "a")
            pyautogui.press("backspace")
            pyautogui.press("escape")
            wait_settle(s.mon)
        else:
            s.click_folder("Archive")
            wait_settle(s.mon, 8.0)
            s.click_folder("Inbox")
            wait_settle(s.mon)
            s.click_row(2)
            wait_settle(s.mon)
            pyautogui.hotkey(*layout["quick_open"])
            time.sleep(0.4)
            s.click_img(*layout["quick_box"])
            pyautogui.write("invoice", interval=0)
            wait_settle(s.mon, 4.0)
            pyautogui.hotkey("ctrl", "a")
            pyautogui.press("backspace")
            pyautogui.hotkey(*layout["quick_close"])
            wait_settle(s.mon)
        s.click_row(2)
        pyautogui.hotkey("ctrl", "home") if False else None
    finally:
        s.quit()
    time.sleep(1.0)


# ------------------------------------------------------------------ scenarios
class Suite:
    def __init__(self, app, layout, screen):
        self.app = app
        self.layout = layout
        self.screen = screen
        self.s = None
        self.results = []
        self.last_click = None

    def run_action(self, name, kind, fn, note=""):
        s = self.s
        t0 = time.perf_counter()
        start = s.mon.mark()
        out = fn(t0) or {}
        settle_ms = wait_settle(s.mon, timeout=float(out.get("settle_timeout", 2.5)))
        end = s.mon.mark()
        wall = end[0] - t0
        lat = [v for v in out.get("latencies_ms", []) if v is not None]
        cpu_s = max(0.0, (end[1] - start[1]) / 1e9)
        rec = {
            "name": name,
            "kind": kind,
            "note": out.get("note", note),
            "latencies_ms": out.get("latencies_ms", []),
            "median_ms": statistics.median(lat) if lat else None,
            "p95_ms": p95(lat),
            "min_ms": min(lat) if lat else None,
            "max_ms": max(lat) if lat else None,
            "cpu_s": cpu_s,
            "cpu_pct": cpu_s / wall * 100.0 if wall > 0 else None,
            "wall_s": wall,
            "settle_ms": settle_ms,
            "mem_start_mb": start[2] / 2**20,
            "mem_peak_mb": s.mon.peak_between(t0, end[0]) / 2**20,
            "mem_end_mb": end[2] / 2**20,
            "rss_end_mb": end[3] / 2**20,
            "verified": out.get("verified", True),
        }
        self.results.append(rec)
        med = "n/a" if rec["median_ms"] is None else f"{rec['median_ms']:.1f} ms"
        print(f"  {name:<15} {kind:<22} {med:<10} cpu={cpu_s:.2f}s "
              f"mem={rec['mem_start_mb']:.0f}/{rec['mem_peak_mb']:.0f}/{rec['mem_end_mb']:.0f} MiB"
              + ("" if rec["verified"] else "  [UNVERIFIED]"), flush=True)
        return rec

    def run(self):
        s = Session(self.app, self.layout, self.screen).start()
        self.s = s
        try:
            wait_settle(s.mon, 4.0)
            self.scenarios()
        finally:
            s.quit()
            self.s = None
        return self.results

    def scenarios(self):
        L = self.layout
        s = self.s
        # make sure Mail + Inbox is showing
        s.click_key(L["mail"])
        time.sleep(0.25)
        s.click_folder("Inbox")
        wait_settle(s.mon)
        # let startup/Gloda transients settle before the first baseline
        time.sleep(3.0)
        wait_settle(s.mon)

        # idle
        def idle(t0):
            time.sleep(10.0)
            return {"latencies_ms": [], "verified": True, "note": "10 s with no input"}
        self.run_action("idle", "idle CPU / memory", idle)

        def measure_row_click(idx, settle=True):
            r = s.rect()
            baseline = self.screen.grab(r, L["reading_region"])
            t = time.perf_counter()
            s.click_row(idx)
            lat = self.screen.wait_change(r, L["reading_region"], baseline, t)
            if settle:
                wait_settle(s.mon, 1.5)
            return lat

        # open plain, html, attachment (several rows; html alternates with a plain row)
        def open_rows(clicks, label):
            def fn(t0):
                lats = []
                for idx, record in clicks:
                    lat = measure_row_click(idx)
                    if record:
                        lats.append(lat)
                return {"latencies_ms": lats, "verified": all(v is not None for v in lats), "note": label}
            return fn
        self.run_action("open-plain", "first screen change", open_rows(
            [(2, True), (4, True), (6, True)], "rows 2/4/6: text/plain"))
        self.run_action("open-html", "first screen change", open_rows(
            [(8, True), (2, False), (8, True), (2, False), (8, True)],
            "row 8: multipart/alternative HTML (alternated with row 2)"))
        self.run_action("open-attach", "first screen change", open_rows(
            [(1, True), (3, True), (5, True)], "rows 1/3/5: multipart/mixed with attachment"))

        # read 20 messages with Down
        def read_many(t0):
            s.click_row(0)
            wait_settle(s.mon, 1.5)
            lats = []
            for i in range(20):
                r = s.rect()
                baseline = self.screen.grab(r, L["reading_region"])
                t = time.perf_counter()
                pyautogui.press("down")
                lat = self.screen.wait_change(r, L["reading_region"], baseline, t, timeout=3.0)
                lats.append(lat)
                time.sleep(0.03)
            return {"latencies_ms": lats, "verified": all(v is not None for v in lats),
                    "note": "20 consecutive Down presses, rows 0-20"}
        self.run_action("read-20", "per-message screen change", read_many)

        # search in quick filter
        def search(t0):
            if L["quick_open"]:
                pyautogui.hotkey(*L["quick_open"])
                time.sleep(0.35)
            s.click_img(*L["quick_box"])
            time.sleep(0.15)
            r = s.rect()
            baseline = self.screen.grab(r, L["search_region"])
            t = time.perf_counter()
            pyautogui.write("invoice", interval=0)
            typed_ms = (time.perf_counter() - t) * 1000.0
            lat = self.screen.wait_change(r, L["search_region"], baseline, t, timeout=4.0, threshold=0.003)
            wait_settle(s.mon, 3.0)
            pyautogui.hotkey("ctrl", "a")
            pyautogui.press("backspace")
            if L["quick_close"]:
                pyautogui.hotkey(*L["quick_close"])
            else:
                pyautogui.press("escape")
            wait_settle(s.mon, 2.5)
            return {"latencies_ms": [lat], "verified": lat is not None,
                    "note": f"quick filter 'invoice', typing {typed_ms:.0f} ms"}
        self.run_action("search", "first result repaint", search, "quick filter query: invoice")

        # folder switch Inbox -> Archive -> Inbox
        def folders(t0):
            lats = []
            for target in ("Archive", "Inbox"):
                r = s.rect()
                baseline = self.screen.grab(r, L["list_region"])
                t = time.perf_counter()
                s.click_folder(target)
                lat = self.screen.wait_change(r, L["list_region"], baseline, t, timeout=4.0)
                lats.append(lat)
                wait_settle(s.mon, 2.5)
            return {"latencies_ms": lats, "verified": all(v is not None for v in lats),
                    "note": "Inbox -> Archive (500 msgs) -> Inbox"}
        self.run_action("folders", "first list repaint", folders)

        # tabs
        def tabs(t0):
            lats = []
            for name, kind, val in L["tabs"]:
                r = s.rect()
                baseline = self.screen.grab(r, L["main_region"])
                t = time.perf_counter()
                if kind == "click":
                    s.click_img(*val)
                else:
                    pyautogui.hotkey("ctrl", val)
                lat = self.screen.wait_change(r, L["main_region"], baseline, t, timeout=5.0, threshold=0.01)
                lats.append(lat)
                wait_settle(s.mon, 2.0)
                s.click_key(L["mail"])
                wait_settle(s.mon, 1.5)
            return {"latencies_ms": lats, "verified": all(v is not None for v in lats),
                    "note": "Address Book, Calendar, Tasks, Settings (then back to Mail)"}
        self.run_action("tabs", "first screen change", tabs)

        # reply compose: select plain message row 2, then open reply
        def reply(t0):
            setup_t = time.perf_counter()
            s.click_row(2)
            wait_settle(s.mon, 2.0)
            r = s.rect()
            before = [h for h, _t, _r, _o in all_windows(s.proc.pid)]
            t = time.perf_counter()
            if L["reply"][0] == "key":
                pyautogui.press(L["reply"][1])
            else:
                pyautogui.hotkey(*L["reply"])
            new_hwnd = None
            while time.perf_counter() - t < 5.0:
                for h, _t, _r, _o in all_windows(s.proc.pid):
                    if h != s.hwnd and h not in before:
                        new_hwnd = h
                        break
                if new_hwnd:
                    break
                time.sleep(0.005)
            lat = (time.perf_counter() - t) * 1000.0 if new_hwnd else None
            if new_hwnd:
                time.sleep(0.3)
                _u.PostMessageW(new_hwnd, WM_CLOSE, 0, 0)
                end = time.perf_counter() + 5.0
                while time.perf_counter() < end:
                    if not any(h == new_hwnd for h, _t, _r, _o in all_windows(s.proc.pid)):
                        break
                    time.sleep(0.02)
                wait_settle(s.mon, 2.0)
            return {"latencies_ms": [lat], "verified": lat is not None,
                    "note": "Reply compose window created and closed"}
        self.run_action("reply-compose", "new window mapped", reply)

        # scroll
        def scroll(t0):
            s.click_row(0)
            wait_settle(s.mon, 1.5)
            r = s.rect()
            baseline = self.screen.grab(r, L["list_region"])
            sx, sy = L["scroll_pos"]
            px, py = r[0] + sx, r[1] + sy
            t = time.perf_counter()
            wheel_at(px, py, -3)
            lat = self.screen.wait_change(r, L["list_region"], baseline, t, timeout=3.0, threshold=0.01)
            for _ in range(18):
                wheel_at(px, py, -3)
                time.sleep(0.02)
            wait_settle(s.mon, 2.0)
            # back to the top / first row
            s.click_row(0)
            pyautogui.press("home")
            wait_settle(s.mon, 1.5)
            return {"latencies_ms": [lat], "verified": lat is not None,
                    "note": "19 wheel steps over the message list"}
        self.run_action("scroll", "first list repaint", scroll)

        # resize
        def resize(t0):
            lats = []
            for target in ((120, 70, 1120, 700), WINDOW_RECT):
                t = time.perf_counter()
                _u.SetWindowPos(s.hwnd, HWND_TOPMOST, target[0], target[1], target[2], target[3], SWP_SHOWWINDOW)
                # wait for CPU settle after relayout
                wait_settle(s.mon, 2.5)
                lats.append((time.perf_counter() - t) * 1000.0)
                time.sleep(0.5)
            return {"latencies_ms": lats, "verified": True,
                    "note": "shrink to 1120x700 and restore 1500x920 (relayout to CPU quiet)"}
        self.run_action("resize", "relayout settle", resize)

        # rest
        def rest(t0):
            time.sleep(15.0)
            return {"latencies_ms": [], "verified": True, "note": "15 s after the suite"}
        self.run_action("rest", "idle CPU / memory", rest)

    def soak(self, seconds):
        """Repeated read (8 messages) + rest (6 s) cycles."""
        s = Session(self.app, self.layout, self.screen, "-soak").start()
        self.s = s
        try:
            s.click_key(self.layout["mail"])
            time.sleep(0.25)
            s.click_folder("Inbox")
            wait_settle(s.mon, 4.0)
            time.sleep(3.0)
            wait_settle(s.mon, 3.0)
            t0 = time.perf_counter()
            start = s.mon.mark()
            peak = start[2]
            cycles = 0
            opened = 0
            rest_levels = []
            rest_cpu = []
            while time.perf_counter() - t0 < seconds:
                s.click_row(0)
                time.sleep(0.1)
                for i in range(8):
                    pyautogui.press("down")
                    opened += 1
                    time.sleep(0.35)
                wait_settle(s.mon, 2.0)
                peak = max(peak, s.mon.latest()[2])
                r0 = s.mon.mark()
                time.sleep(6.0)
                r1 = s.mon.mark()
                peak = max(peak, r1[2])
                rest_levels.append(r1[2])
                rest_cpu.append((r1[1] - r0[1]) / 1e9 / max(r1[0] - r0[0], 1e-6) * 100.0)
                cycles += 1
            end = s.mon.mark()
            peak = max(peak, end[2], s.mon.peak_between(t0, end[0]))
            return {
                "name": "soak", "seconds": time.perf_counter() - t0, "cycles": cycles,
                "messages_opened": opened,
                "mem_start_mb": start[2] / 2**20, "mem_peak_mb": peak / 2**20,
                "mem_end_mb": end[2] / 2**20, "rss_end_mb": end[3] / 2**20,
                "rest_levels_mb": [v / 2**20 for v in rest_levels],
                "rest_idle_cpu_pct": rest_cpu,
                "grown_mb": (end[2] - start[2]) / 2**20,
            }
        finally:
            s.quit()


def summary_for(results):
    by = {r["name"]: r for r in results}
    return by


def write_report(out_dir, stamp, args, corpus, mbox, results_by_app, soak_by_app, rb_app, tb_app):
    names = ["Rustbird", "Thunderbird"]
    chip, mem, os_name, load_text = bench.system_info()
    commit = subprocess.run(["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, capture_output=True,
                            text=True).stdout.strip()
    dirty = subprocess.run(["git", "status", "--porcelain", "--untracked-files=no"], cwd=ROOT,
                           capture_output=True, text=True).stdout.strip()
    versions = {app.name: bench.app_version(app) for app in (rb_app, tb_app)}
    lines = [
        f"# Interactive benchmark - {datetime.date.today().isoformat()}",
        "",
        f"Generated Inbox of {args.messages:,} complex messages ({bench.fmt_bytes(mbox.stat().st_size)} mbox; "
        f"{corpus.get('plain', 0):,} plain, {corpus.get('long', 0):,} long quoted-text, "
        f"{corpus.get('html_parts', 0):,} HTML parts, {corpus.get('attachments', 0):,} attachments, "
        f"{corpus.get('mixed', 0) + corpus.get('nested', 0):,} mixed/nested multipart) plus a 500-message Archive "
        f"folder, in fresh throw-away profiles after one unmeasured warm-up per app. "
        f"Rustbird @ {commit}{'+dirty' if dirty else ''} (design-parity release app) vs Thunderbird {versions['Thunderbird']}. "
        f"{chip}, {mem} GB, {os_name}; {load_text}.",
        "",
        "## Latency (ms; input -> first screen change, mss capture cadence ~16 ms)",
        "",
        "| Scenario | What is measured | Rustbird median (p95) | Thunderbird median (p95) | Samples |",
        "|---|---|---:|---:|---:|",
    ]
    order = ["open-plain", "open-html", "open-attach", "read-20", "search", "folders",
             "tabs", "reply-compose", "scroll", "resize"]
    for name in order:
        rbr = summary_for(results_by_app["Rustbird"]).get(name)
        tbr = summary_for(results_by_app["Thunderbird"]).get(name)
        if not rbr or not tbr:
            continue
        def cell(r):
            if r["median_ms"] is None:
                return "n/a"
            return f"{r['median_ms']:.1f} ({r['p95_ms']:.1f})"
        kind = rbr["kind"] + (" - " + rbr["note"] if rbr.get("note") else "")
        lines.append(f"| {name} | {kind} | **{cell(rbr)}** | {cell(tbr)} | {len(rbr['latencies_ms'])} |")
    lines += [
        "",
        "## CPU and memory by scenario",
        "",
        "| Scenario | Rustbird CPU s | Thunderbird CPU s | Rustbird private start/peak/end MiB | Thunderbird private start/peak/end MiB |",
        "|---|---:|---:|---:|---:|",
    ]
    for name in ["idle"] + order + ["rest"]:
        rbr = summary_for(results_by_app["Rustbird"]).get(name)
        tbr = summary_for(results_by_app["Thunderbird"]).get(name)
        if not rbr or not tbr:
            continue
        lines.append(
            f"| {name} | {rbr['cpu_s']:.2f} | {tbr['cpu_s']:.2f} | "
            f"{rbr['mem_start_mb']:.0f}/{rbr['mem_peak_mb']:.0f}/{rbr['mem_end_mb']:.0f} | "
            f"{tbr['mem_start_mb']:.0f}/{tbr['mem_peak_mb']:.0f}/{tbr['mem_end_mb']:.0f} |"
        )
    if any(soak_by_app.values()):
        lines += [
            "",
            "## Soak (read + rest cycles)",
            "",
            "| App | Cycles | Messages opened | Memory start/peak/end MiB | Growth MiB | Rest idle CPU % |",
            "|---|---:|---:|---:|---:|---:|",
        ]
        for n in names:
            sk = soak_by_app.get(n)
            if not sk:
                continue
            cpu_med = statistics.median(sk["rest_idle_cpu_pct"]) if sk["rest_idle_cpu_pct"] else 0.0
            lines.append(
                f"| {n} | {sk['cycles']} | {sk['messages_opened']} | "
                f"{sk['mem_start_mb']:.0f}/{sk['mem_peak_mb']:.0f}/{sk['mem_end_mb']:.0f} | "
                f"{sk['grown_mb']:+.1f} | {cpu_med:.1f} |"
            )
    # per-tab details
    lines += ["", "## Raw samples", ""]
    for name in ["open-plain", "open-html", "open-attach", "read-20", "search", "folders",
                 "tabs", "reply-compose", "scroll", "resize"]:
        parts = []
        for n in names:
            rec = summary_for(results_by_app[n]).get(name)
            if not rec:
                continue
            vals = ", ".join("n/a" if v is None else f"{v:.1f}" for v in rec["latencies_ms"])
            parts.append(f"{n} = [{vals}]")
        if parts:
            lines.append(f"- {name}: " + "; ".join(parts))
    lines += [
        "",
        "Method: `bench/aspects.py` (see `bench/README.md`). Windows Win32 process/window APIs; "
        "the app tree is sampled every 50 ms; private memory is committed private bytes and RSS is the "
        "working set. Latency is measured from the input event to the first captured screen change; "
        "`resize` measures relayout until CPU activity settles. Thunderbird runs with a synthetic "
        "local identity so Reply opens a compose window; both apps are isolated from host Thunderbird "
        "profiles and open the same generated Inbox and Archive mailboxes.",
    ]
    md = "\n".join(lines) + "\n"
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / f"aspects-{stamp}.md").write_text(md, encoding="utf-8")
    meta = {
        "platform": platform.system(), "system": os_name, "chip": chip, "commit": commit,
        "versions": versions, "messages": args.messages, "corpus": corpus,
        "results": results_by_app, "soak": soak_by_app,
    }
    (out_dir / f"aspects-{stamp}.json").write_text(json.dumps(meta, indent=2), encoding="utf-8")
    (out_dir / "latest-aspects.md").write_text(md, encoding="utf-8")
    print("\n" + md, flush=True)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--messages", type=int, default=5000)
    ap.add_argument("--rustbird-app", default=None)
    ap.add_argument("--thunderbird-app", default=None)
    ap.add_argument("--soak-seconds", type=int, default=45, help="read+rest soak per app (0 disables)")
    ap.add_argument(
        "--rustbird-storage",
        default="mbox",
        help="Rustbird storage format for the test profile (mbox default, sqlite, parquet-zeroduck, folder, cas)",
    )
    ap.add_argument("--out", default=str(BENCH / "results"))
    ap.add_argument("--no-warmup", action="store_true", help="skip the unmeasured warm-up launch")
    args = ap.parse_args()

    old_cursor = wintypes.POINT()
    _u.GetCursorPos(ctypes.byref(old_cursor))
    rb_app, tb_app, mbox, corpus = prepare_profiles(args)
    layouts = {"Rustbird": LAYOUT["Rustbird"], "Thunderbird": LAYOUT["Thunderbird"]}
    screen = Screen()
    results_by_app = {}
    soak_by_app = {}
    try:
        for app in (rb_app, tb_app):
            layout = layouts[app.name]
            if not args.no_warmup:
                session_warmup(app, layout, screen)
            print(f"measured {app.name} ...", flush=True)
            suite = Suite(app, layout, screen)
            results_by_app[app.name] = suite.run()
            if args.soak_seconds > 0:
                print(f"soak {app.name} ({args.soak_seconds}s) ...", flush=True)
                soak_by_app[app.name] = suite.soak(args.soak_seconds)
                sk = soak_by_app[app.name]
                print(f"  soak: {sk['cycles']} cycles, {sk['messages_opened']} messages, "
                      f"mem {sk['mem_start_mb']:.0f}->{sk['mem_end_mb']:.0f} MiB (peak {sk['mem_peak_mb']:.0f})",
                      flush=True)
    finally:
        try:
            _u.SetCursorPos(old_cursor.x, old_cursor.y)
        except Exception:
            pass
    stamp = datetime.datetime.now().strftime("%Y-%m-%d-%H%M")
    write_report(Path(args.out), stamp, args, corpus, mbox, results_by_app, soak_by_app, rb_app, tb_app)


if __name__ == "__main__":
    main()
