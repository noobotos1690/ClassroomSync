"""
cdp_browser — download Classroom attachments through a dedicated, hidden profile of
any installed Chromium-based browser (Edge, Chrome, Brave, Chromium, Vivaldi), driven
over the Chrome DevTools Protocol (CDP).

For accounts whose Workspace admin blocks the Drive API (see CLAUDE.md §6.3).
The user signs in to Google once, by hand, in a normal window on our own profile
(open_sign_in). Syncs then run that profile headless with a localhost-only
debugging port and let the browser save each file into a private staging folder:
no tabs, no focus stealing, no Downloads guessing.

Never bundles or downloads a browser, never touches the user's own profiles, and
only uses generic Chromium flags. Firefox can't be used (no CDP). No Tk here.
"""

from __future__ import annotations

import atexit
import base64
import json
import ntpath
import os
import re
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path
from urllib.parse import urlparse

import classroom_core as core
import download_engine as engine

PLATFORM = sys.platform  # tests fake other OSes through this
WIN_APP_PATHS = ("msedge.exe", "chrome.exe", "brave.exe", "chromium.exe", "vivaldi.exe")
WIN_DIRS = ((r"Microsoft\Edge", "msedge.exe"), (r"Google\Chrome", "chrome.exe"),
            (r"BraveSoftware\Brave-Browser", "brave.exe"),
            ("Chromium", "chrome.exe"),  # Chromium for Windows ships chrome.exe
            ("Vivaldi", "vivaldi.exe"))
LINUX_NAMES = ("google-chrome", "google-chrome-stable", "chromium", "chromium-browser",
               "brave-browser", "microsoft-edge", "vivaldi")
MAC_APPS = ("Google Chrome", "Microsoft Edge", "Brave Browser", "Chromium", "Vivaldi")
FIREFOX = ("firefox", "librewolf", "waterfox", "floorp")
INSTALL_HINTS = {
    "win32": ("Install one, for example in a terminal:\n"
              "    winget install Google.Chrome\n"
              "    winget install Hibbiki.Chromium\n"
              "or point the app to an installed one with “Choose browser…”."),
    "darwin": "Install Google Chrome, Microsoft Edge, Brave or Chromium into /Applications.",
    "linux": ("Install Chromium or Google Chrome from your distribution, for example\n"
              "    sudo apt install chromium      (Debian)\n"
              "    sudo dnf install chromium      (Fedora)\n"
              "    sudo pacman -S chromium        (Arch)\n"
              "Prefer a regular package over snap/flatpak: their sandbox can block the app's folders."),
}
SIGN_IN_URL = "https://accounts.google.com/ServiceLogin?continue=https://classroom.google.com"
COMMON_FLAGS = ["--no-first-run", "--no-default-browser-check"]
WANTED_EVENTS = ("Browser.downloadWillBegin", "Browser.downloadProgress", "Page.loadEventFired")
NOT_SIGNED_IN = (
    "The built-in browser isn't signed in to Google (or not with your Classroom account).\n\n"
    "Click “Sign in to Google for downloads…”, sign in with your university account, "
    "close that window, then Sync again.")
# What a Google page says about the file it stands in for, read by its structure (Google
# translates the words): the virus-scan warning's form and older pages' links lead on to the
# file; uc-error-* is an error page such as "Too many users have viewed or downloaded this file".
READ_PAGE = r"""(d, base) => {
  const out = {title: d.title};
  const form = d.querySelector('form#download-form');
  const old = d.querySelector('a#uc-download-link[href*="confirm="]');
  const data = (d.documentElement.innerHTML.match(/"downloadUrl":"(https:[^"]+)"/) || [])[1];
  if (form) {
    const u = new URL(form.getAttribute('action') || '', base);
    for (const i of form.querySelectorAll('input[type=hidden][name]')) u.searchParams.set(i.name, i.value);
    out.next = u.href;
  } else if (old) out.next = new URL(old.getAttribute('href'), base).href;
  else if (data) out.next = JSON.parse('"' + data + '"');
  const err = d.querySelector('.uc-error-subcaption') || d.querySelector('.uc-error-caption');
  if (err) out.error = err.textContent.replace(/\s+/g, ' ').trim().slice(0, 300);
  return out;
}"""
PAGE_STATE = ("(() => Object.assign((" + READ_PAGE + ")(document, location.href), {status: "
              "(performance.getEntriesByType('navigation')[0] || {}).responseStatus || 0}))()")
# download_engine's transport: one range request, run by the page, so the browser adds its
# own cookies (they never leave it). Bytes come back base64-encoded.
FETCH_JS = r"""async (url, start, end, ms) => {
  try {
    const r = await fetch(url, {credentials: 'include', cache: 'no-store', signal: AbortSignal.timeout(ms),
                                headers: {Range: `bytes=${start}-${end}`}});
    const h = k => r.headers.get(k) || '';
    const out = {status: r.status, url: r.url, range: h('content-range'), etag: h('etag'),
                 modified: h('last-modified'), disposition: h('content-disposition')};
    if (h('content-type').startsWith('text/html')) {
      const page = new DOMParser().parseFromString(await r.text(), 'text/html');
      return Object.assign(out, (""" + READ_PAGE + r""")(page, r.url));
    }
    if (r.status !== 206) { if (r.body) r.body.cancel(); return out; }
    const blob = await r.blob();
    out.data = await new Promise((ok, ko) => { const f = new FileReader();
      f.onload = () => ok(f.result.slice(f.result.indexOf(',') + 1)); f.onerror = () => ko(f.error);
      f.readAsDataURL(blob); });
    return out;
  } catch (e) { return {status: 0, message: String(e)}; }
}"""


class NotSignedIn(core.SetupError):
    """Google sent the dedicated profile to the sign-in page."""


class NoBrowser(core.SetupError):
    """No Chromium-based browser is installed."""


def _loaded(ev: dict, sid: str) -> bool:
    return ev["method"] == "Page.loadEventFired" and ev.get("sessionId") == sid


# ── discovery ─────────────────────────────────────────────────────────
def _exists(p: str) -> bool:
    return os.path.isfile(p)


def _app_paths(exe: str) -> list[str]:
    """Windows registry App Paths, HKCU before HKLM."""
    import winreg
    out = []
    for hive in (winreg.HKEY_CURRENT_USER, winreg.HKEY_LOCAL_MACHINE):
        try:
            with winreg.OpenKey(hive, rf"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe}") as k:
                out.append(winreg.QueryValueEx(k, "")[0].strip('"'))
        except OSError:
            pass
    return out


def _candidates() -> list[str]:
    if PLATFORM == "win32":
        bases = [os.environ[v] for v in ("ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA")
                 if os.environ.get(v)]
        return ([p for exe in WIN_APP_PATHS for p in _app_paths(exe)]
                + [ntpath.join(b, vendor, "Application", exe) for vendor, exe in WIN_DIRS for b in bases])
    if PLATFORM == "darwin":
        return [f"/Applications/{a}.app/Contents/MacOS/{a}" for a in MAC_APPS]
    found = [p for n in LINUX_NAMES if (p := shutil.which(n))]
    return sorted(found, key=sandboxed)  # regular packages before snap/flatpak (stable sort)


def sandboxed(exe: str) -> bool:
    """Snap/flatpak build, or a wrapper script that runs one: its sandbox may block our folders."""
    real = os.path.realpath(exe)
    if any(k in p.replace("\\", "/") for p in (exe, real) for k in ("/snap/", "flatpak")):
        return True
    try:
        with open(real, "rb") as f:
            head = f.read(4096)
    except OSError:
        return False
    return head.startswith(b"#!") and (b"/snap/" in head or b"flatpak run" in head)


def _file(exe: str) -> str:
    return exe.lower().replace("\\", "/").rsplit("/", 1)[-1]


def browser_name(exe: str) -> str:
    """Short name for the profile folder: edge, chrome, brave, chromium, vivaldi, or the exe name."""
    if "chromium" in exe.lower():
        return "chromium"
    for key in ("edge", "brave", "vivaldi", "chrome"):
        if key in _file(exe):
            return key
    return re.sub(r"[^a-z0-9]+", "-", _file(exe).rsplit(".", 1)[0]).strip("-") or "browser"


def check_browser(exe: str) -> str:
    """Name of a browser the user picked; refuses Firefox (it has no CDP)."""
    if any(k in _file(exe) for k in FIREFOX):
        raise core.SetupError(f"{exe} is Firefox, which has no Chrome DevTools Protocol.\n\n"
                              "Choose a Chromium-based browser: Edge, Chrome, Brave, Chromium or Vivaldi.")
    return browser_name(exe)


def find_browser(preferred: str = "") -> tuple[str, str]:
    """(name, exe) of the Chromium-based browser to use: CLASSROOM_SYNC_BROWSER_PATH, then the
    app's "browser_path" setting (preferred), then the first one installed. Raises NoBrowser."""
    for p in (os.environ.get("CLASSROOM_SYNC_BROWSER_PATH", ""), preferred):
        p = p.strip().strip('"')
        if p and _exists(p):
            return check_browser(p), p
    for p in _candidates():
        if _exists(p) and not any(k in _file(p) for k in FIREFOX):  # App Paths can outlive an uninstall
            return browser_name(p), p
    raise NoBrowser("No Chromium-based browser (Edge, Chrome, Brave, Chromium or Vivaldi) was found.\n\n"
                    + INSTALL_HINTS.get(PLATFORM, INSTALL_HINTS["linux"]))


def profile_dir(name: str = "") -> Path:
    """Our own profile, one per browser (profiles aren't portable across browsers); "" = all.
    Never the user's profile; also Chromium 136+ ignores --remote-debugging-port on the default one."""
    return core.config_dir() / "browser-profile" / name


def open_sign_in(preferred: str = "") -> str:
    """Normal window on our profile for the user to sign in by hand; returns the browser name."""
    name, exe = find_browser(preferred)
    subprocess.Popen([exe, f"--user-data-dir={profile_dir(name)}", *COMMON_FLAGS, SIGN_IN_URL],
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return name


# ── session ───────────────────────────────────────────────────────────
class CDPSession:
    """Hidden browser on our profile, driven over CDP. Use as a context manager.
    exe defaults to find_browser(); profile to profile_dir(<browser name>)."""

    def __init__(self, exe: str | None = None, profile: Path | None = None,
                 headless: bool | None = None):
        self.exe = exe
        self.profile = Path(profile) if profile else None
        self.headless = (os.environ.get("CLASSROOM_SYNC_HEADLESS", "1") != "0"
                         if headless is None else headless)
        self.staging = core.config_dir() / "browser-downloads"
        self.proc: subprocess.Popen | None = None
        self.ws = None
        self.ua = ""
        self._cv = threading.Condition()
        self._next_id = 0
        self._results: dict[int, dict] = {}
        self._events: list[dict] = []
        self._closed = False
        self._fetch_tabs: dict[str, str | None] = {}  # origin → sessionId of a tab parked there
        self._fetch_lock = threading.Lock()

    def __enter__(self) -> "CDPSession":
        return self.start()

    def __exit__(self, *exc) -> None:
        self.close()

    # ── lifecycle ──────────────────────────────────────────────────────
    def start(self) -> "CDPSession":
        self.exe = self.exe or find_browser()[1]
        self.profile = self.profile or profile_dir(browser_name(self.exe))
        self.profile.mkdir(parents=True, exist_ok=True)
        try:  # Windows keeps this file locked while a browser runs on the profile
            (self.profile / "lockfile").unlink(missing_ok=True)
        except OSError:
            raise core.SetupError("The Classroom Sync browser window is still open "
                                  "(or still syncing). Close it, then try again.") from None
        port_file = self.profile / "DevToolsActivePort"
        port_file.unlink(missing_ok=True)
        shutil.rmtree(self.staging, ignore_errors=True)
        self.staging.mkdir(parents=True, exist_ok=True)
        # Port 0 = random free port on 127.0.0.1. No --remote-allow-origins: we
        # connect without an Origin header, so web pages can't use the port.
        args = [self.exe, f"--user-data-dir={self.profile}", *COMMON_FLAGS,
                "--remote-debugging-port=0", "--disable-extensions"]
        if self.headless:
            args.append("--headless=new")
        self.proc = subprocess.Popen(args + ["about:blank"], stdin=subprocess.DEVNULL,
                                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        atexit.register(self._kill)  # app closed mid-sync: no debuggable browser left behind
        try:
            deadline = time.monotonic() + 30
            while len(lines := self._read(port_file)) < 2:
                if self.proc.poll() is not None:
                    raise core.SetupError("The browser closed right after starting. Close every "
                                          "Classroom Sync browser window and try again.")
                if time.monotonic() > deadline:
                    raise core.SetupError("The browser didn't start within 30 seconds.")
                time.sleep(0.2)
            import websocket  # websocket-client
            self.ws = websocket.create_connection(f"ws://127.0.0.1:{lines[0]}{lines[1]}",
                                                  suppress_origin=True, timeout=10)
            self.ws.settimeout(None)
            threading.Thread(target=self._reader, args=(self.ws,), daemon=True).start()
            self.send("Browser.setDownloadBehavior", {
                "behavior": "allowAndName", "downloadPath": str(self.staging), "eventsEnabled": True})
            if self.headless:  # "HeadlessChrome" in the UA invites bot checks
                self.ua = self.send("Browser.getVersion")["userAgent"].replace("HeadlessChrome", "Chrome")
        except BaseException:
            self.close()
            raise
        return self

    @staticmethod
    def _read(p: Path) -> list[str]:
        try:
            return p.read_text().split()
        except OSError:
            return []

    def _kill(self) -> None:
        if self.proc and self.proc.poll() is None:
            self.proc.kill()

    def close(self) -> None:
        if self.ws:
            try:
                self.send("Browser.close", timeout=5)  # clean exit flushes cookies to disk
            except Exception:
                pass
            try:
                self.ws.close()
            except Exception:
                pass
        if self.proc:
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(10)
            atexit.unregister(self._kill)
        shutil.rmtree(self.staging, ignore_errors=True)
        self.ws = self.proc = None

    # ── protocol ───────────────────────────────────────────────────────
    def _reader(self, ws) -> None:
        try:
            while True:
                msg = json.loads(ws.recv())
                with self._cv:
                    if "id" in msg:
                        self._results[msg["id"]] = msg
                    elif (msg.get("method") in WANTED_EVENTS
                          and msg.get("params", {}).get("state") != "inProgress"):
                        self._events.append(msg)
                    self._cv.notify_all()
        except Exception:  # socket closed: the browser exited or close() ran
            with self._cv:
                self._closed = True
                self._cv.notify_all()

    def send(self, method: str, params: dict | None = None, session: str | None = None,
             timeout: float = 30, stop_event: threading.Event | None = None) -> dict:
        with self._cv:
            self._next_id += 1
            mid = self._next_id
        msg = {"id": mid, "method": method, "params": params or {}}
        if session:
            msg["sessionId"] = session
        self.ws.send(json.dumps(msg))
        deadline = time.monotonic() + timeout
        with self._cv:
            while mid not in self._results and not self._closed:
                if stop_event is not None and stop_event.is_set():
                    raise core.SyncCancelled()
                if (left := deadline - time.monotonic()) <= 0:
                    break
                self._cv.wait(min(0.5, left))
            res = self._results.pop(mid, None)
        if res is None:
            raise TimeoutError(f"{method}: no answer from the browser")
        if "error" in res:
            raise RuntimeError(f"{method}: {res['error'].get('message')}")
        return res.get("result", {})

    def _wait_event(self, match, timeout: float, stop_event) -> dict | None:
        deadline = time.monotonic() + timeout
        with self._cv:
            while True:
                for ev in self._events:
                    if match(ev):
                        self._events.remove(ev)
                        return ev
                if stop_event is not None and stop_event.is_set():
                    raise core.SyncCancelled()
                left = deadline - time.monotonic()
                if left <= 0 or self._closed:
                    return None
                self._cv.wait(min(0.5, left))

    def _open(self, url: str, timeout: float) -> tuple[str, str]:
        """New hidden tab navigated to url → (targetId, sessionId); close it with _close_tab."""
        tid = self.send("Target.createTarget", {"url": "about:blank"})["targetId"]
        try:
            sid = self.send("Target.attachToTarget", {"targetId": tid, "flatten": True})["sessionId"]
            if self.ua:
                self.send("Network.setUserAgentOverride", {"userAgent": self.ua}, sid)
            self.send("Page.enable", {}, sid)  # for Page.loadEventFired
            try:
                self.send("Page.navigate", {"url": url}, sid, timeout=timeout)
            except TimeoutError:
                pass  # slow server: a download may still begin
        except BaseException:
            self._close_tab(tid)
            raise
        return tid, sid

    def _eval(self, sid: str, expression: str, timeout: float = 30, stop_event=None):
        res = self.send("Runtime.evaluate", {"expression": expression, "awaitPromise": True,
                                             "returnByValue": True}, sid, timeout, stop_event)
        return res.get("result", {}).get("value")

    def _url(self, tid: str) -> str:
        return self.send("Target.getTargetInfo", {"targetId": tid})["targetInfo"].get("url", "")

    def _on_sign_in_page(self, tid: str) -> bool:
        return urlparse(self._url(tid)).hostname == "accounts.google.com"

    def _close_tab(self, tid: str, sid: str = "") -> None:
        with self._cv:
            self._events = [e for e in self._events if not sid or e.get("sessionId") != sid]
        try:
            self.send("Target.closeTarget", {"targetId": tid}, timeout=5)
        except Exception:
            pass

    # ── public ─────────────────────────────────────────────────────────
    def resolve(self, url: str, timeout: float = 30) -> str:
        """Where url ends up after its redirects (in a hidden tab, closed again)."""
        tid, sid = self._open(url, timeout)
        try:
            self._wait_event(lambda e: _loaded(e, sid), timeout, None)
            return self._url(tid)
        finally:
            self._close_tab(tid, sid)

    def is_signed_in(self) -> bool:
        # Signed out, Google redirects to accounts.google.com or to the
        # edu.google.com marketing page, so only "stayed on Classroom" counts.
        return urlparse(self.resolve("https://classroom.google.com")).hostname == "classroom.google.com"

    def fetch(self, url: str, start: int, end: int, stop_event: threading.Event | None = None) -> dict:
        """Bytes start..end of url as download_engine's answer dict. The request runs in a hidden
        tab parked on <origin>/robots.txt (one per site, kept for the session), so it is
        same-origin (no CORS) and the browser adds its own cookies."""
        p = urlparse(url)
        origin = f"{p.scheme}://{p.netloc}"
        with self._fetch_lock:
            if origin not in self._fetch_tabs:
                tid, sid = self._open(origin + "/robots.txt", 30)
                self._wait_event(lambda e: _loaded(e, sid), 30, stop_event)
                if self._eval(sid, "location.origin") != origin:  # redirected off the site
                    self._close_tab(tid, sid)
                    sid = None
                self._fetch_tabs[origin] = sid
            sid = self._fetch_tabs[origin]
        if not sid:
            return {"status": 0, "message": f"can't open a page on {origin}"}
        # a whole piece must arrive within this (≥ 3.4 KB/s for 2 MB): longer means a stalled connection
        secs = max(600.0, core.env_number("CLASSROOM_SYNC_BROWSER_TIMEOUT", 180))
        a = self._eval(sid, f"({FETCH_JS})({json.dumps(url)}, {int(start)}, {int(end)}, {int(secs * 1000)})",
                       secs + 15, stop_event) or {"status": 0, "message": "no answer from the page"}
        if "data" in a:
            a["data"] = base64.b64decode(a["data"])
        return a

    def download(self, url: str, stop_event: threading.Event | None = None) -> tuple[Path, str] | None:
        """Fetch url into the staging folder → (file named by guid, suggested filename), or None
        when no download starts. Raises download_engine.Refused when Google answers with an
        error page (no access, quota) instead of the file."""
        start_timeout = core.env_number("CLASSROOM_SYNC_BROWSER_TIMEOUT", 180)
        max_time = core.env_number("CLASSROOM_SYNC_BROWSER_MAX_TIME", 3600)
        deadline = time.monotonic() + start_timeout
        tid, sid = self._open(url, start_timeout)
        guid, done, hops = None, False, 0
        try:
            while True:  # a page loading instead of a download: sign-in, a warning or an error
                ev = self._wait_event(
                    lambda e: _loaded(e, sid) or (e["method"] == "Browser.downloadWillBegin"
                                                  and e["params"].get("frameId") == tid),
                    deadline - time.monotonic(), stop_event)
                if ev is None or _loaded(ev, sid):
                    if self._on_sign_in_page(tid):
                        raise NotSignedIn(NOT_SIGNED_IN)
                    if ev is None:
                        return None
                    page = self._eval(sid, PAGE_STATE) or {}
                    if page.get("next") and hops < engine.MAX_HOPS and engine.same_site(page["next"], url):
                        hops += 1  # e.g. "Download anyway" on Drive's virus-scan warning
                        try:
                            self.send("Page.navigate", {"url": page["next"]}, sid)
                        except TimeoutError:
                            pass  # slow server: a download may still begin
                    elif page.get("error"):
                        raise engine.Refused(page["error"])
                    elif page.get("status", 0) >= 400:
                        raise engine.Refused(f"HTTP {page['status']} ({page.get('title') or 'error page'})")
                    continue  # an ordinary page may still start a download
                break
            begin = ev
            guid = begin["params"]["guid"]
            end = self._wait_event(
                lambda e: e["method"] == "Browser.downloadProgress" and e["params"].get("guid") == guid,
                max_time, stop_event)
            done = bool(end) and end["params"].get("state") == "completed"
            if not done:
                return None
            return self.staging / guid, begin["params"].get("suggestedFilename") or ""
        finally:
            if guid and not done:
                try:
                    self.send("Browser.cancelDownload", {"guid": guid}, timeout=5)
                except Exception:
                    pass
            self._close_tab(tid, sid)
