"""download_engine against an in-memory range server (no browser, no network):
pieces over several connections, resume, retries, Drive's pages, the speed limit.

    python -m unittest discover -s tests -v
"""

import json
import os
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

TMP = Path(tempfile.mkdtemp(prefix="cs-engine-test-"))
os.environ["APPDATA"] = os.environ["XDG_CONFIG_HOME"] = str(TMP / "config")
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import classroom_core as core  # noqa: E402
import download_engine as de  # noqa: E402

URL = "https://drive.usercontent.google.com/download?id=f1&export=download&confirm=t"
KB = 1024


class FakeServer:
    """fetch(url, start, end) over `data`, answering like Drive's file host."""

    def __init__(self, size=1024 * KB, pages=None):
        self.data = bytes(i * 7 % 251 for i in range(size))
        self.etag = '"v1"'
        self.pages = pages or {}  # url → answer dict (an HTML page)
        self.calls: list[tuple[str, int, int, str]] = []
        self.fail: dict[int, int] = {}  # start → how many times that request fails first
        self.stop_after = None  # (n calls, event): set the event after n calls
        self.lock = threading.Lock()

    def __call__(self, url, start, end):
        with self.lock:
            self.calls.append((url, start, end, threading.current_thread().name))
            n = len(self.calls)
            if self.fail.get(start, 0):
                self.fail[start] -= 1
                raise OSError("connection reset")
        if self.stop_after and n >= self.stop_after[0]:
            self.stop_after[1].set()
        time.sleep(0.005)
        if url in self.pages:
            return self.pages[url]
        end = min(end, len(self.data) - 1)
        return {"status": 206, "url": url, "range": f"bytes {start}-{end}/{len(self.data)}",
                "etag": self.etag, "disposition": "attachment; filename*=UTF-8''Lecture%201%20%E2%80%93%20Trees.pdf",
                "data": self.data[start:end + 1]}

    def pieces(self, since=0):
        return [c[1] for c in self.calls[since:]]


class EngineTest(unittest.TestCase):
    def setUp(self):
        self.parts = Path(tempfile.mkdtemp(dir=TMP))
        p = mock.patch.object(de, "BACKOFF", (0, 0, 0))
        p.start()
        self.addCleanup(p.stop)

    def get(self, server, **kw):
        kw.setdefault("piece", 64 * KB)
        return de.download(server, URL, "f1", self.parts, log=lambda s: None, **kw)

    def test_pieces_over_several_connections(self):
        srv = FakeServer()
        path, name = self.get(srv, connections=4)
        self.assertEqual(path.read_bytes(), srv.data)
        self.assertEqual(name, "Lecture 1 – Trees.pdf")
        self.assertEqual(sorted(srv.pieces()), list(range(0, len(srv.data), 64 * KB)))  # each piece once
        self.assertGreater(len({c[3] for c in srv.calls[1:]}), 1, "pieces came over one connection only")
        self.assertFalse((self.parts / "f1.json").exists())

    def test_resume_after_stop(self):
        srv, stop = FakeServer(), threading.Event()
        srv.stop_after = (6, stop)
        with self.assertRaises(core.SyncCancelled):
            self.get(srv, connections=2, stop_event=stop)
        state = json.loads((self.parts / "f1.json").read_text())
        self.assertGreaterEqual(len(state["done"]), 5)
        srv.stop_after, before = None, len(srv.calls)
        logs = []
        path, _ = de.download(srv, URL, "f1", self.parts, piece=64 * KB, log=logs.append)
        self.assertEqual(path.read_bytes(), srv.data)
        again = srv.pieces(before)[1:]  # after the probe
        self.assertFalse(set(again) & {i * 64 * KB for i in state["done"]}, "finished pieces fetched again")
        self.assertTrue(any(line.strip().startswith("resuming at") for line in logs), logs)

    def test_changed_file_starts_over(self):
        srv, stop = FakeServer(), threading.Event()
        srv.stop_after = (6, stop)
        with self.assertRaises(core.SyncCancelled):
            self.get(srv, stop_event=stop)
        srv.stop_after, srv.etag, srv.data = None, '"v2"', bytes(reversed(srv.data))
        before = len(srv.calls)
        path, _ = self.get(srv)
        self.assertEqual(path.read_bytes(), srv.data)
        self.assertEqual(len(srv.pieces(before)), 16)  # every piece again (the probe is piece 0)

    def test_failed_requests_are_retried(self):
        srv = FakeServer()
        srv.fail = {3 * 64 * KB: 2}
        path, _ = self.get(srv)
        self.assertEqual(path.read_bytes(), srv.data)

    def test_gives_up_and_keeps_finished_pieces(self):
        srv = FakeServer()
        srv.fail = {5 * 64 * KB: 99}
        with self.assertRaisesRegex(OSError, "connection reset"):
            self.get(srv, connections=1)
        self.assertEqual(json.loads((self.parts / "f1.json").read_text())["done"], [0, 1, 2, 3, 4])

    def test_drive_pages(self):
        warn = {"status": 200, "next": URL + "&uuid=1"}
        srv = FakeServer(pages={URL: warn})
        path, _ = self.get(srv)  # "can't scan for viruses" → its form, then the file
        self.assertEqual((path.read_bytes(), srv.calls[1][0]), (srv.data, URL + "&uuid=1"))
        quota = {"status": 200, "error": "Too many users have viewed or downloaded this file recently."}
        with self.assertRaisesRegex(de.Refused, "Too many users"):
            self.get(FakeServer(pages={URL: quota}))
        with self.assertRaisesRegex(de.Refused, "HTTP 403"):
            self.get(FakeServer(pages={URL: {"status": 403}}))
        # not followed off Google, a full answer (no ranges) and no answer → download another way
        for answer in ({"status": 200, "next": "https://evil.example/x"}, {"status": 200}, {"status": 0}):
            with self.subTest(answer):
                self.assertIsNone(self.get(FakeServer(pages={URL: answer})))
        self.assertFalse(de.same_site("javascript:alert(1)", URL))
        self.assertTrue(de.same_site("https://doc-0g-docs.googleusercontent.com/x", URL))

    def test_speed_limit(self):
        srv = FakeServer(size=384 * KB)
        t = time.monotonic()
        # pieces shrink to a second's budget (256 KB): the probe, then one that waits 0.5 s
        self.get(srv, limiter=de.Limiter(256 * KB), piece=de.PIECE)
        self.assertGreaterEqual(time.monotonic() - t, 0.4)
        self.assertEqual(srv.pieces(), [0, 256 * KB])

    def test_stop_while_waiting_for_the_limit(self):
        stop = threading.Event()
        threading.Timer(0.2, stop.set).start()
        t = time.monotonic()
        with self.assertRaises(core.SyncCancelled):
            de.Limiter(1 * KB).take(100 * KB, stop)
        self.assertLess(time.monotonic() - t, 1.5)

    def test_filename(self):
        for header, want in (('attachment; filename="notes.pdf"', "notes.pdf"),
                             ("attachment; filename=plain.docx", "plain.docx"),
                             ("attachment; filename=\"x.pdf\"; filename*=UTF-8''%C3%A9t%C3%A9.pdf", "été.pdf"),
                             ("", "")):
            self.assertEqual(de._filename(header), want, header)

    def test_prune(self):
        old, new = self.parts / "old.part", self.parts / "new.part"
        old.write_bytes(b"x")
        new.write_bytes(b"x")
        os.utime(old, (time.time() - 31 * 86400,) * 2)
        de.prune(self.parts)
        self.assertEqual((old.exists(), new.exists()), (False, True))


if __name__ == "__main__":
    unittest.main()
