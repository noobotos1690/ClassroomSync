"""CDPSession against a fake CDP websocket server, and browser discovery on a fake
filesystem / registry / PATH (no real browser needed).

    python -m unittest discover -s tests -v

Set CLASSROOM_SYNC_TEST_REAL_BROWSER=1 to also run RealBrowserTest, which starts the
installed Chromium-based browser headless on a throwaway profile (never the app's or yours).
"""

import base64
import contextlib
import hashlib
import http.server
import json
import os
import re
import socket
import struct
import sys
import tempfile
import threading
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest import mock
from urllib.parse import urlparse

TMP = Path(tempfile.mkdtemp(prefix="cs-edge-test-"))
os.environ["APPDATA"] = os.environ["XDG_CONFIG_HOME"] = str(TMP / "config")
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import classroom_core as core  # noqa: E402
import cdp_browser as cb  # noqa: E402
import download_engine as engine  # noqa: E402

WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
FILE = bytes(range(256)) * 4  # what fetch() ranges are cut from
PAGES = {  # what PAGE_STATE reads on a page, by the URL's last part
    "quota": {"status": 200, "error": "Too many users have viewed or downloaded this file recently."},
    "missing": {"status": 404, "title": "Error 404 (Not Found)!!1"},
    "virus": {"status": 200, "next": "https://drive.usercontent.google.com/file/big.pdf"},
}


class FakeCDP:
    """Browser-level CDP endpoint, scripted by URL:
    .../file/<name>  download that completes ("slow" in the name: never completes)
    needs-login      page redirected to accounts.google.com
    classroom.google.com  stays (signed in) or goes to edu.google.com (signed out)
    anything else    an HTML page and no download (PAGES: what's on it)
Runtime.evaluate answers location.origin, FETCH_JS (ranges of FILE) and PAGE_STATE."""

    def __init__(self, profile: Path, signed_in: bool):
        self.sock = socket.create_server(("127.0.0.1", 0))
        self.calls: list[tuple[str, dict, str | None]] = []
        self.origin = "not connected"
        self.staging: Path | None = None
        self.urls: dict[str, str] = {}
        self.fetches: list[tuple[str, str, int, int]] = []  # (sessionId, url, start, end)
        self.signed_in = signed_in
        self.lock = threading.Lock()
        self.n = 0
        (profile / "DevToolsActivePort").write_text(f"{self.sock.getsockname()[1]}\n/devtools/browser/fake\n")
        threading.Thread(target=self._serve, daemon=True).start()

    def methods(self):
        return [c[0] for c in self.calls]

    def params(self, method):
        return next(p for m, p, _ in self.calls if m == method)

    def _serve(self):
        self.conn, _ = self.sock.accept()
        self.sock.close()
        f = self.conn.makefile("rb")
        headers = {}
        while (line := f.readline().decode()) not in ("\r\n", ""):
            if ":" in line:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()
        self.origin = headers.get("origin")
        accept = base64.b64encode(hashlib.sha1((headers["sec-websocket-key"] + WS_GUID).encode()).digest())
        self.conn.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
                          b"Connection: Upgrade\r\nSec-WebSocket-Accept: " + accept + b"\r\n\r\n")
        while (msg := self._recv(f)) is not None:
            self._handle(json.loads(msg))
        self.conn.close()

    @staticmethod
    def _recv(f):
        hdr = f.read(2)
        if len(hdr) < 2 or hdr[0] & 0x0F == 8:
            return None
        n = hdr[1] & 0x7F
        if n == 126:
            n = struct.unpack(">H", f.read(2))[0]
        elif n == 127:
            n = struct.unpack(">Q", f.read(8))[0]
        mask = f.read(4) if hdr[1] & 0x80 else b"\0\0\0\0"
        return bytes(b ^ mask[i % 4] for i, b in enumerate(f.read(n))).decode()

    def _send(self, obj):
        data = json.dumps(obj).encode()
        n = len(data)
        head = (bytes([0x81, n]) if n < 126 else bytes([0x81, 126]) + struct.pack(">H", n))
        with self.lock:
            self.conn.sendall(head + data)

    def _handle(self, msg):
        m, p, sid = msg["method"], msg.get("params", {}), msg.get("sessionId")
        self.calls.append((m, p, sid))
        result, after = {}, []
        if m == "Browser.setDownloadBehavior":
            self.staging = Path(p["downloadPath"])
        elif m == "Browser.getVersion":
            result = {"userAgent": "Mozilla/5.0 (Windows NT 10.0) HeadlessChrome/140.0 Safari/537.36 Edg/140.0"}
        elif m == "Target.createTarget":
            self.n += 1
            result = {"targetId": f"T{self.n}"}
            self.urls[result["targetId"]] = p["url"]
            after = [{"method": "Target.targetCreated", "params": {}}]  # noise the client must ignore
        elif m == "Target.attachToTarget":
            result = {"sessionId": "S" + p["targetId"]}
        elif m == "Page.navigate":
            tid, url = sid[1:], p["url"]
            if "/file/" in url:
                guid, name = f"guid-{tid}", url.rsplit("/", 1)[1]
                result = {"frameId": tid, "errorText": "net::ERR_ABORTED"}
                after = [{"method": "Browser.downloadWillBegin",
                          "params": {"frameId": tid, "guid": guid, "url": url, "suggestedFilename": name}},
                         {"method": "Browser.downloadProgress", "params": {"guid": guid, "state": "inProgress"}}]
                if "slow" not in name:
                    (self.staging / guid).write_bytes(name.encode())
                    after.append({"method": "Browser.downloadProgress",
                                  "params": {"guid": guid, "state": "completed"}})
            else:
                if "classroom.google.com" in url:
                    url = "https://classroom.google.com/h" if self.signed_in else \
                        "https://edu.google.com/workspace-for-education/products/classroom/"
                elif "needs-login" in url:
                    url = "https://accounts.google.com/ServiceLogin?continue=x"
                self.urls[tid] = url
                result = {"frameId": tid}
                after = [{"method": "Page.loadEventFired", "params": {"timestamp": 1}, "sessionId": sid}]
        elif m == "Runtime.evaluate":
            expr, url = p["expression"], self.urls.get(sid[1:], "")
            if expr == "location.origin":
                value = "{0.scheme}://{0.netloc}".format(urlparse(url))
            elif expr.startswith("(async (url"):  # FETCH_JS(url, start, end, ms)
                u, a, b, _ = json.loads("[" + expr.rsplit(")(", 1)[1][:-1] + "]")
                self.fetches.append((sid, u, a, b))
                data = FILE[a:b + 1]
                value = {"status": 206, "url": u, "range": f"bytes {a}-{a + len(data) - 1}/{len(FILE)}",
                         "data": base64.b64encode(data).decode()}
            else:  # PAGE_STATE
                value = PAGES.get(url.rsplit("/", 1)[-1], {"status": 200})
            result = {"result": {"type": "object", "value": value}}
        elif m == "Target.getTargetInfo":
            result = {"targetInfo": {"targetId": p["targetId"], "url": self.urls.get(p["targetId"], "")}}
        elif m == "Browser.close":
            self._send({"id": msg["id"], "result": {}})
            self.conn.close()
            return
        self._send({"id": msg["id"], "result": result, **({"sessionId": sid} if sid else {})})
        for ev in after:
            self._send(ev)


class FakeProc:
    """Stands in for subprocess.Popen(browser): starts a FakeCDP for the --user-data-dir."""
    signed_in = True
    last: "FakeProc | None" = None
    launches = 0

    def __init__(self, args, **_kw):
        self.args = args
        profile = Path(next(a.split("=", 1)[1] for a in args if a.startswith("--user-data-dir=")))
        self.server = FakeCDP(profile, FakeProc.signed_in)
        self.returncode = None
        FakeProc.last = self
        FakeProc.launches += 1

    def poll(self):
        return self.returncode

    def wait(self, timeout=None):
        self.returncode = 0
        return 0

    def kill(self):
        self.returncode = -9


class CDPSessionTest(unittest.TestCase):
    def setUp(self):
        self.profile = Path(tempfile.mkdtemp(dir=TMP)) / "profile"
        p = mock.patch.object(cb.subprocess, "Popen", FakeProc)
        p.start()
        self.addCleanup(p.stop)
        FakeProc.signed_in = True
        os.environ["CLASSROOM_SYNC_BROWSER_TIMEOUT"] = "1.5"
        self.addCleanup(os.environ.pop, "CLASSROOM_SYNC_BROWSER_TIMEOUT", None)

    def session(self):
        return cb.CDPSession("fake-edge.exe", profile=self.profile, headless=True)

    def test_download_completes_and_browser_is_closed(self):
        with self.session() as s:
            path, name = s.download("https://docs.google.com/file/Lab sheet.docx")
            self.assertEqual(name, "Lab sheet.docx")
            self.assertEqual(path, s.staging / "guid-T1")
            self.assertEqual(path.read_bytes(), b"Lab sheet.docx")
            staging = s.staging
        proc, srv = FakeProc.last, FakeProc.last.server
        self.assertIn(f"--user-data-dir={self.profile}", proc.args)
        self.assertIn("--remote-debugging-port=0", proc.args)
        self.assertIn("--headless=new", proc.args)
        self.assertNotIn("--remote-allow-origins=*", proc.args)
        self.assertIsNone(srv.origin, "must connect without an Origin header")
        self.assertEqual(srv.params("Browser.setDownloadBehavior"),
                         {"behavior": "allowAndName", "downloadPath": str(staging), "eventsEnabled": True})
        ua = srv.params("Network.setUserAgentOverride")["userAgent"]
        self.assertNotIn("Headless", ua)
        self.assertIn("Chrome/140.0", ua)
        self.assertIn("Target.closeTarget", srv.methods())
        self.assertEqual(srv.methods()[-1], "Browser.close")
        self.assertEqual(proc.returncode, 0)  # exited cleanly, wasn't killed
        self.assertFalse(staging.exists())

    def test_no_download_returns_none_after_timeout(self):
        with self.session() as s:
            t = time.monotonic()
            self.assertIsNone(s.download("https://docs.google.com/document/d/locked/export?format=docx"))
            self.assertLess(time.monotonic() - t, 4)
            self.assertNotIn("Browser.cancelDownload", FakeProc.last.server.methods())

    def test_redirect_to_sign_in_raises_quickly(self):
        with self.session() as s:
            t = time.monotonic()
            with self.assertRaises(cb.NotSignedIn):
                s.download("https://docs.google.com/needs-login")
            self.assertLess(time.monotonic() - t, 1.0)  # from the load event, not the 1.5 s timeout
        self.assertTrue(issubclass(cb.NotSignedIn, core.SetupError))

    def test_error_pages_fail_fast_and_the_virus_warning_is_passed(self):
        with self.session() as s:
            t = time.monotonic()
            with self.assertRaisesRegex(engine.Refused, "Too many users"):
                s.download("https://drive.usercontent.google.com/quota")
            with self.assertRaisesRegex(engine.Refused, r"HTTP 404 \(Error 404"):
                s.download("https://drive.usercontent.google.com/missing")
            self.assertLess(time.monotonic() - t, 1.0)  # from the page, not the 1.5 s timeout
            path, name = s.download("https://drive.usercontent.google.com/virus")  # "Download anyway"
            self.assertEqual(name, "big.pdf")

    def test_fetch_runs_in_one_tab_on_the_files_site(self):
        url = "https://drive.usercontent.google.com/download?id=f1&export=download&confirm=t"
        with self.session() as s:
            path, _ = engine.download(lambda u, a, b: s.fetch(u, a, b), url, "f1",
                                      Path(tempfile.mkdtemp(dir=TMP)), piece=100, log=lambda x: None)
            self.assertEqual(path.read_bytes(), FILE)
            srv = FakeProc.last.server
            self.assertEqual([p["url"] for m, p, _ in srv.calls if m == "Page.navigate"],
                             ["https://drive.usercontent.google.com/robots.txt"])  # same-origin, once
            self.assertEqual({(f[0], f[1]) for f in srv.fetches}, {("ST1", url)})
            self.assertEqual(len(srv.fetches), 11)

    def test_is_signed_in(self):
        with self.session() as s:
            self.assertTrue(s.is_signed_in())
        FakeProc.signed_in = False
        with self.session() as s:
            self.assertFalse(s.is_signed_in())

    def test_stop_cancels_running_download(self):
        stop = threading.Event()
        threading.Timer(0.3, stop.set).start()
        with self.session() as s:
            with self.assertRaises(core.SyncCancelled):
                s.download("https://drive.google.com/file/slow-video.mp4", stop)
        srv = FakeProc.last.server
        self.assertEqual(srv.params("Browser.cancelDownload"), {"guid": "guid-T1"})
        self.assertEqual(srv.methods()[-1], "Browser.close")

    def test_parallel_downloads_are_matched_to_their_tab(self):
        names = [f"file {i}.pdf" for i in range(8)]
        with self.session() as s, ThreadPoolExecutor(4) as ex:
            results = list(ex.map(lambda n: s.download(f"https://x/file/{n}"), names))
            for (path, name), want in zip(results, names):
                self.assertEqual(name, want)
                self.assertEqual(path.read_bytes(), want.encode())
            self.assertEqual(s._events, [])

    def test_error_inside_session_still_closes_browser(self):
        with self.assertRaises(ZeroDivisionError):
            with self.session():
                1 / 0
        self.assertEqual(FakeProc.last.returncode, 0)
        self.assertEqual(FakeProc.last.server.methods()[-1], "Browser.close")

    def test_missing_browser_is_a_setup_error(self):
        with mock.patch.object(cb, "_candidates", return_value=[]),                 mock.patch.dict(os.environ, {"CLASSROOM_SYNC_BROWSER_PATH": ""}):
            with self.assertRaises(cb.NoBrowser):
                cb.CDPSession(profile=self.profile).start()
        self.assertTrue(issubclass(cb.NoBrowser, core.SetupError))

    def test_default_profile_is_per_browser(self):
        with cb.CDPSession(r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe", headless=False):
            pass
        self.assertIn(f"--user-data-dir={cb.profile_dir('brave')}", FakeProc.last.args)
        self.assertNotIn("--headless=new", FakeProc.last.args)

    @unittest.skipUnless(core.IS_WINDOWS, "Windows locks the profile's lockfile")
    def test_profile_in_use_is_refused(self):
        self.profile.mkdir(parents=True)
        launches = FakeProc.launches
        with open(self.profile / "lockfile", "w"):
            with self.assertRaises(core.SetupError):
                self.session().start()
        self.assertEqual(FakeProc.launches, launches)

    def test_only_generic_chromium_flags(self):
        with self.session():
            pass
        flags = {a.split("=", 1)[0] for a in FakeProc.last.args[1:-1]}
        self.assertEqual(flags, {"--user-data-dir", "--remote-debugging-port", "--no-first-run",
                                 "--no-default-browser-check", "--headless", "--disable-extensions"})


WIN = {"ProgramFiles": r"C:\Program Files", "ProgramFiles(x86)": r"C:\Program Files (x86)",
       "LOCALAPPDATA": r"C:\Users\s\AppData\Local"}
EDGE = r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
BRAVE = r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"
CHROME = r"C:\Program Files\Google\Chrome\Application\chrome.exe"
CHROMIUM = r"C:\Users\s\AppData\Local\Chromium\Application\chrome.exe"
VIVALDI = r"C:\Users\s\AppData\Local\Vivaldi\Application\vivaldi.exe"


class DiscoveryTest(unittest.TestCase):
    """find_browser() on a fake OS: which files exist, registry App Paths, PATH."""

    def find(self, platform, files=(), app_paths=None, which=None, env=None, preferred=""):
        files = set(files) | set((which or {}).values())  # which() only returns existing files
        with contextlib.ExitStack() as stack:
            stack.enter_context(mock.patch.object(cb, "PLATFORM", platform))
            stack.enter_context(mock.patch.object(cb, "_exists", lambda p: p in files))
            stack.enter_context(mock.patch.object(cb, "_app_paths", lambda exe: (app_paths or {}).get(exe, [])))
            stack.enter_context(mock.patch.object(cb.shutil, "which", lambda n: (which or {}).get(n)))
            stack.enter_context(mock.patch.dict(os.environ, {"CLASSROOM_SYNC_BROWSER_PATH": "", **(env or {})}))
            return cb.find_browser(preferred)

    def test_windows(self):
        cases = [  # (what, existing files, registry App Paths, expected)
            ("Edge missing (stale registry entry) but Brave present → Brave",
             [BRAVE], {"msedge.exe": [EDGE]}, ("brave", BRAVE)),
            ("a registry entry wins over install dirs", [BRAVE, CHROME], {"chrome.exe": [CHROME]}, ("chrome", CHROME)),
            ("Edge before Chrome before Brave", [BRAVE, CHROME, EDGE], {}, ("edge", EDGE)),
            ("per-user Chromium ships chrome.exe", [CHROMIUM], {}, ("chromium", CHROMIUM)),
            ("per-user Vivaldi", [VIVALDI], {}, ("vivaldi", VIVALDI)),
        ]
        for what, files, reg, want in cases:
            with self.subTest(what):
                self.assertEqual(self.find("win32", files, reg, env=WIN), want)

    def test_windows_nothing_found(self):
        with self.assertRaises(cb.NoBrowser) as ctx:
            self.find("win32", [], {"msedge.exe": [EDGE]}, env=WIN)
        for hint in ("winget install Google.Chrome", "winget install Hibbiki.Chromium", "Choose browser"):
            self.assertIn(hint, str(ctx.exception))

    def test_explicit_paths(self):
        mine = r"D:\Apps\Brave\brave.exe"
        self.assertEqual(self.find("win32", [mine, CHROME], env=WIN, preferred=mine), ("brave", mine))
        self.assertEqual(self.find("win32", [mine, CHROME], env={**WIN, "CLASSROOM_SYNC_BROWSER_PATH": CHROME},
                                   preferred=mine), ("chrome", CHROME))  # env beats the setting
        self.assertEqual(self.find("win32", [CHROME], env=WIN, preferred=mine), ("chrome", CHROME))  # gone
        fox = r"C:\Program Files\Mozilla Firefox\firefox.exe"
        with self.assertRaisesRegex(core.SetupError, "Firefox") as ctx:
            self.find("win32", [fox, CHROME], env=WIN, preferred=fox)
        self.assertNotIsInstance(ctx.exception, cb.NoBrowser)

    def test_linux(self):
        self.assertEqual(self.find("linux", which={"chromium": "/usr/bin/chromium"}),
                         ("chromium", "/usr/bin/chromium"))
        self.assertEqual(self.find("linux", which={"google-chrome-stable": "/usr/bin/google-chrome-stable"}),
                         ("chrome", "/usr/bin/google-chrome-stable"))
        # a snap build is used only when nothing else is installed
        snap = {"chromium-browser": "/snap/bin/chromium", "brave-browser": "/usr/bin/brave-browser"}
        self.assertEqual(self.find("linux", which=snap), ("brave", "/usr/bin/brave-browser"))
        name, exe = self.find("linux", which={"chromium": "/snap/bin/chromium"})
        self.assertEqual((name, cb.sandboxed(exe)), ("chromium", True))
        with self.assertRaisesRegex(cb.NoBrowser, "apt install chromium"):
            self.find("linux")

    def test_macos(self):
        brave = "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"
        self.assertEqual(self.find("darwin", [brave]), ("brave", brave))

    def test_sandboxed(self):
        d = Path(tempfile.mkdtemp(dir=TMP))
        for name, content, want in (
                ("flatpak-wrapper", b'#!/bin/sh\nexec flatpak run org.chromium.Chromium "$@"\n', True),
                ("snap-wrapper", b'#!/bin/sh\nexec /snap/bin/chromium "$@"\n', True),
                ("chrome-wrapper", b"#!/bin/bash\n# no snapshots here\nexec /opt/google/chrome/chrome\n", False),
                ("chrome-binary", b"\x7fELF\x02\x01 /snap/ inside a binary", False)):
            (d / name).write_bytes(content)
            with self.subTest(name):
                self.assertEqual(cb.sandboxed(str(d / name)), want)
        self.assertTrue(cb.sandboxed("/var/lib/flatpak/exports/bin/org.chromium.Chromium"))

    def test_browser_name(self):
        for exe, want in ((EDGE, "edge"), (CHROME, "chrome"), (CHROMIUM, "chromium"), (BRAVE, "brave"),
                          ("/usr/bin/google-chrome-stable", "chrome"), ("/usr/bin/chromium-browser", "chromium"),
                          ("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge", "edge"),
                          (r"C:\Opera GX\opera.exe", "opera")):
            self.assertEqual(cb.browser_name(exe), want, exe)


@unittest.skipUnless(os.environ.get("CLASSROOM_SYNC_TEST_REAL_BROWSER") == "1",
                     "set CLASSROOM_SYNC_TEST_REAL_BROWSER=1 (needs an installed Chromium-based browser)")
class RealBrowserTest(unittest.TestCase):
    def test_real_browser(self):
        big = bytes(i * 7 % 251 for i in range(5 << 20))
        pages = {  # Drive-like pages, matched by structure as Google's are
            "/warn": '<form id="download-form" action="/big" method="get"><input type="submit" value="Download">'
                     '<input type="hidden" name="confirm" value="t"><input type="hidden" name="uuid" value="u1">'
                     "</form>",
            "/quota": '<p class="uc-error-caption">Sorry</p><p class="uc-error-subcaption">Too many users '
                      "have viewed or downloaded this file recently.</p>",
        }

        class H(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                path, status, headers = self.path.split("?")[0], 200, {"Content-Type": "text/html"}
                rng = re.fullmatch(r"bytes=(\d+)-(\d+)", self.headers.get("Range", ""))
                if path == "/big":  # takes ranges, like Drive's file host
                    a, b = (int(rng[1]), min(int(rng[2]), len(big) - 1)) if rng else (0, len(big) - 1)
                    body, status = big[a:b + 1], 206 if rng else 200
                    headers = {"Content-Type": "application/pdf", "ETag": '"v1"',
                               "Content-Disposition": 'attachment; filename="Book.pdf"'}
                    if rng:
                        headers["Content-Range"] = f"bytes {a}-{b}/{len(big)}"
                elif path == "/file":
                    body = b"%PDF-1.4 x" * 500
                    headers["Content-Disposition"] = 'attachment; filename="Lecture 1.pdf"'
                elif path == "/gone":
                    body, status = b"<title>Error 404 (Not Found)!!1</title>", 404
                else:
                    body = f"<html><title>t</title>{pages.get(path, 'no access')}</html>".encode()
                self.send_response(status)
                for k, v in {**headers, "Content-Length": str(len(body))}.items():
                    self.send_header(k, v)
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *a):
                pass

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        base = f"http://127.0.0.1:{srv.server_port}"
        profile = Path(tempfile.mkdtemp(dir=TMP)) / "real-profile"
        with mock.patch.dict(os.environ, {"CLASSROOM_SYNC_BROWSER_TIMEOUT": "5"}):
            with cb.CDPSession(profile=profile) as s:
                path, name = s.download(base + "/file")
                self.assertEqual((name, path.stat().st_size), ("Lecture 1.pdf", 5000))
                self.assertIsNone(s.download(base + "/page"))
                with self.assertRaisesRegex(engine.Refused, "Too many users"):
                    s.download(base + "/quota")
                with self.assertRaisesRegex(engine.Refused, "HTTP 404"):
                    s.download(base + "/gone")
                path, name = s.download(base + "/warn")  # the warning's form, then the file
                self.assertEqual((name, path.read_bytes() == big), ("Book.pdf", True))
                # pieces over 4 connections, in the page, after the warning page
                path, name = engine.download(lambda u, a, b: s.fetch(u, a, b), base + "/warn", "big",
                                             Path(tempfile.mkdtemp(dir=TMP)), log=lambda x: None)
                self.assertEqual((name, path.read_bytes() == big), ("Book.pdf", True))
                with self.assertRaisesRegex(engine.Refused, "Too many users"):
                    engine.download(lambda u, a, b: s.fetch(u, a, b), base + "/quota", "q",
                                    Path(tempfile.mkdtemp(dir=TMP)), log=lambda x: None)
                with self.assertRaises(core.SetupError):  # profile busy
                    cb.CDPSession(cb.find_browser()[1], profile=profile).start()
                self.assertFalse(s.is_signed_in())  # fresh profile (needs internet)
                proc = s.proc
        self.assertIsNotNone(proc.poll())
        srv.shutdown()
        srv.server_close()


if __name__ == "__main__":
    unittest.main()
