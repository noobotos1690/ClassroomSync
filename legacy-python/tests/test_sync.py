"""Syncer + GUI tests with fakes (no Google, no real browser): API, browser and chromium
modes, the DriveBlocked fallback, env vars, settings migration and a GUI run.

    python -m unittest discover -s tests -v
"""

import json
import os
import re
import shutil
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

TMP = Path(tempfile.mkdtemp(prefix="cs-sync-test-"))
os.environ["APPDATA"] = os.environ["XDG_CONFIG_HOME"] = str(TMP / "config")
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import httplib2  # noqa: E402
from googleapiclient.errors import HttpError  # noqa: E402

import classroom_core as core  # noqa: E402
import cdp_browser as cb  # noqa: E402

EMAIL = "student@ewu.edu.bd"
COURSE = {"id": "c1", "name": "CSE 246: Algorithms", "section": "1"}


def drive_file(fid, title, link):
    return {"driveFile": {"driveFile": {"id": fid, "title": title, "alternateLink": link}}}


MATERIALS = [  # listed newest first on purpose: the Syncer sorts by creationTime
    {"id": "m2", "title": "Lecture 2: Trees?", "creationTime": "2026-09-10T08:00:00Z",
     "updateTime": "2026-09-10T08:00:00Z",
     "materials": [drive_file("f2", "Slides", "https://docs.google.com/presentation/d/f2/edit")]},
    {"id": "m1", "title": "Lecture 1", "creationTime": "2026-09-01T08:00:00Z",
     "updateTime": "2026-09-01T08:00:00Z",
     "materials": [drive_file("f1", "notes.pdf", "https://drive.google.com/file/d/f1/view"),
                   drive_file("locked", "Exam key.pdf", "https://drive.google.com/file/d/locked/view"),
                   {"form": {"title": "Quiz", "formUrl": "https://docs.google.com/forms/d/q/viewform"}},
                   {"youtubeVideo": {"title": "Intro", "alternateLink": "https://youtu.be/x"}}]},
]
WORK = [{"id": "w1", "title": "Lab 1", "creationTime": "2026-09-05T08:00:00Z",
         "updateTime": "2026-09-05T09:00:00Z", "dueDate": {"year": 2026, "month": 9, "day": 12},
         "maxPoints": 10,
         "materials": [drive_file("f3", "Lab sheet", "https://docs.google.com/document/d/f3/edit")]}]
FILENAMES = {"f1": "notes.pdf", "f2": "Slides.pptx", "f3": "Lab sheet.docx",  # what a browser saves
             "t1": "Assignment 1-DP.docx", "s1": "main.cpp", "s2": "lab3.zip", "s3": "Report draft.docx",
             "s4": "draft.py", "s5": "main.cpp"}
REFUSED = {}  # Drive file ID → the error page Google shows instead (FakeSession.fetch)
SUB_PAGES: list = []  # my studentSubmissions, one list per page; empty = none (the default)
SUB_CALLS: list = []  # kwargs of every studentSubmissions.list call


def list_submissions(pageToken=None, **kw):
    SUB_CALLS.append(kw)
    i = int(pageToken or 0)
    more = {"nextPageToken": str(i + 1)} if i + 1 < len(SUB_PAGES) else {}
    return Req({"studentSubmissions": SUB_PAGES[i] if SUB_PAGES else [], **more})


def W(name):  # the folder/file name the Syncer gives on this OS
    return core.sanitize(name, 80, windows=core.IS_WINDOWS)


EXPECTED = {
    f"{W(COURSE['name'])}/Materials/2026-09-01 Lecture 1/notes.pdf",
    f"{W(COURSE['name'])}/Materials/2026-09-10 {W('Lecture 2: Trees?')}/Slides.pptx",
    f"{W(COURSE['name'])}/Assignments/2026-09-05 Lab 1/Lab sheet.docx",
}


class Req:
    def __init__(self, result=None, error=None, data=b""):
        self.result, self.error, self.data = result, error, data

    def execute(self):
        if self.error:
            raise self.error
        return self.result


def http_error(status, reason, message):
    body = json.dumps({"error": {"code": status, "message": message,
                                 "errors": [{"reason": reason, "message": message}]}}).encode()
    return HttpError(httplib2.Response({"status": status}), body)


def fake_classroom():
    api = SimpleNamespace(
        list=lambda **kw: Req({"courses": [COURSE]}),
        courseWorkMaterials=lambda: SimpleNamespace(list=lambda **kw: Req({"courseWorkMaterial": MATERIALS})),
        courseWork=lambda: SimpleNamespace(list=lambda **kw: Req({"courseWork": WORK}),
                                           studentSubmissions=lambda: SimpleNamespace(list=list_submissions)),
        announcements=lambda: SimpleNamespace(list=lambda **kw: Req({"announcements": []})),
    )
    return SimpleNamespace(courses=lambda: api)


class FakeDrive:
    META = {
        "f1": {"id": "f1", "name": "notes.pdf", "mimeType": "application/pdf",
               "modifiedTime": "2026-09-01T07:00:00Z"},
        "f2": {"id": "f2", "name": "Slides", "mimeType": "application/vnd.google-apps.presentation",
               "modifiedTime": "2026-09-10T07:00:00Z"},
        "f3": {"id": "f3", "name": "Lab sheet", "mimeType": "application/vnd.google-apps.document",
               "modifiedTime": "2026-09-05T07:00:00Z"},
        **{fid: {"id": fid, "name": name, "mimeType": mime, "modifiedTime": "2026-03-09T07:00:00Z"}
           for fid, name, mime in (
               ("t1", "Assignment 1-DP.docx", "application/vnd.openxmlformats-officedocument."
                                              "wordprocessingml.document"),
               ("s1", "main.cpp", "text/x-c++src"), ("s2", "lab3.zip", "application/zip"),
               ("s3", "Report draft", "application/vnd.google-apps.document"),
               ("s4", "draft.py", "text/x-python"), ("s5", "main.cpp", "text/x-c++src"))},
    }

    def __init__(self, blocked=False):
        self.blocked, self.about_calls = blocked, 0

    def about(self):
        self.about_calls += 1
        err = http_error(403, "domainPolicy", "The domain administrators have disabled Drive apps.")
        return SimpleNamespace(get=lambda **kw: Req(error=err) if self.blocked
                               else Req({"user": {"emailAddress": EMAIL}}))

    def files(self):
        def get(fileId, **kw):
            if fileId not in self.META:
                return Req(error=http_error(403, "insufficientFilePermissions", "no access"))
            return Req(self.META[fileId])
        return SimpleNamespace(get=get,
                               export_media=lambda fileId, mimeType: Req(data=b"exported " + fileId.encode()),
                               get_media=lambda fileId, **kw: Req(data=b"binary " + fileId.encode()))


class FakeMediaDownload:
    def __init__(self, fh, request, chunksize=0):
        self.fh, self.request = fh, request

    def next_chunk(self, num_retries=0):
        self.fh.write(self.request.data)
        return None, True


BRAVE_EXE = "C:/Program Files/BraveSoftware/Brave-Browser/Application/brave.exe"


def fake_find_browser(preferred=""):
    return "brave", BRAVE_EXE


class FakeSession:
    """Stands in for cdp_browser.CDPSession inside the Syncer and the GUI."""
    instances: list["FakeSession"] = []
    signed_in = True

    def __init__(self, exe=None, profile=None, headless=None):
        self.exe, self.urls, self.closed = exe, [], False
        FakeSession.instances.append(self)

    def start(self):
        self.staging = core.config_dir() / "fake-staging"
        self.staging.mkdir(parents=True, exist_ok=True)
        return self

    def close(self):
        self.closed = True

    def __enter__(self):
        return self.start()

    def __exit__(self, *exc):
        self.close()

    def is_signed_in(self):
        return FakeSession.signed_in

    def download(self, url, stop_event=None):
        self.urls.append(url)
        fid = re.search(r"(?:/d/|id=)([\w-]+)", url).group(1)
        if fid not in FILENAMES:
            return None
        time.sleep(0.05)
        p = self.staging / f"guid-{fid}"
        p.write_bytes(b"edge " + fid.encode())
        return p, FILENAMES[fid]

    def fetch(self, url, start, end, stop_event=None):  # download_engine's transport
        if start == 0:
            self.urls.append(url)
        fid = re.search(r"id=([\w-]+)", url).group(1)
        if fid in REFUSED:
            return {"status": 200, "error": REFUSED[fid]}
        if fid not in FILENAMES:
            return {"status": 0}  # no answer: the Syncer falls back to a browser download
        data = b"edge " + fid.encode()
        end = min(end, len(data) - 1)
        return {"status": 206, "url": url, "range": f"bytes {start}-{end}/{len(data)}", "etag": '"1"',
                "disposition": f'attachment; filename="{FILENAMES[fid]}"', "data": data[start:end + 1]}

    def resolve(self, url):
        return url


def tree(root: Path) -> set[str]:
    return {p.relative_to(root).as_posix() for p in root.rglob("*")
            if p.is_file() and p.name not in ("_info.md", core.MANIFEST_NAME)}


class SyncTestBase(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(dir=TMP)) / "Classroom"
        SUB_CALLS.clear()
        FakeSession.instances.clear()
        FakeSession.signed_in = True
        for p in (mock.patch.object(core, "MediaIoBaseDownload", FakeMediaDownload),
                  mock.patch.object(cb, "CDPSession", FakeSession),
                  mock.patch.object(cb, "find_browser", fake_find_browser),
                  mock.patch.dict(os.environ)):
            p.start()
            self.addCleanup(p.stop)
        for k in [k for k in os.environ if k.startswith("CLASSROOM_SYNC_")]:
            del os.environ[k]

    def syncer(self, mode, drive=None, root=None, **kw):
        return core.Syncer(fake_classroom(), drive or FakeDrive(blocked=True), root or self.root,
                           mode=mode, email=EMAIL, log=lambda s: None, **kw)

    def manifest(self):
        return json.loads((self.root / core.MANIFEST_NAME).read_text(encoding="utf-8"))


class ApiModeTest(SyncTestBase):
    def test_layout_dates_names_and_second_run(self):
        drive = FakeDrive()
        stats = self.syncer("auto", drive).run([COURSE])
        self.assertEqual(stats, {"new": 3, "updated": 0, "unchanged": 0, "failed": 1, "submitted": 0})
        self.assertEqual(tree(self.root), EXPECTED)
        course = self.root / W(COURSE["name"])
        lab = course / "Assignments/2026-09-05 Lab 1"
        self.assertEqual((lab / "Lab sheet.docx").read_bytes(), b"exported f3")
        self.assertEqual(int((lab / "Lab sheet.docx").stat().st_mtime),
                         int(core.parse_time("2026-09-05T07:00:00Z").timestamp()))
        info = (lab / "_info.md").read_text(encoding="utf-8")
        self.assertIn("- Points: 10", info)
        self.assertIn("- Due: 2026-09-1", info)
        lec1 = (course / "Materials/2026-09-01 Lecture 1/_info.md").read_text(encoding="utf-8")
        for text in ("Exam key.pdf (open online)", "Form: Quiz", "YouTube: Intro"):
            self.assertIn(text, lec1)
        self.assertEqual(sorted(p.name for p in (course / "Materials").iterdir())[0], "2026-09-01 Lecture 1")
        self.assertEqual(self.syncer("auto", drive).run([COURSE])["unchanged"], 3)
        self.assertEqual(FakeSession.instances, [])


class BrowserModeTest(SyncTestBase):
    def test_default_browser_mode(self):
        downloads = Path(tempfile.mkdtemp(dir=TMP))
        (downloads / "unrelated.txt").write_text("mine")
        opened = []

        def fake_open(url, new=0):  # behaves like Chromium: .crdownload, then the real name
            opened.append(url)
            fid = re.search(r"(?:/d/|id=)([\w-]+)", url).group(1)
            if fid in FILENAMES:
                def later(n=len(opened)):
                    tmp = downloads / f"Unconfirmed {n}.crdownload"
                    tmp.write_bytes(b"x" * 10)
                    time.sleep(0.3)
                    tmp.rename(downloads / FILENAMES[fid])
                threading.Thread(target=later).start()
            return True

        with mock.patch.object(core.webbrowser, "open", fake_open), \
                mock.patch.object(core.BrowserDownloader.__init__, "__defaults__", (2, 1800)):
            stats = self.syncer("browser", downloads=downloads).run([COURSE])
            self.assertEqual(stats, {"new": 3, "updated": 0, "unchanged": 0, "failed": 1, "submitted": 0})
            self.assertEqual(tree(self.root), EXPECTED)
            self.assertIn("https://docs.google.com/document/d/f3/export?format=docx&authuser=student%40ewu.edu.bd",
                          opened)
            self.assertEqual(sorted(p.name for p in downloads.iterdir()), ["unrelated.txt"])
            self.assertEqual(self.manifest()["failed"], {"m1:locked": "2026-09-01T08:00:00Z"})
            opened.clear()
            stats = self.syncer("browser", downloads=downloads).run([COURSE])
            self.assertEqual((opened, stats["unchanged"]), ([], 3))
        self.assertEqual(FakeSession.instances, [])


class ChromiumModeTest(SyncTestBase):
    def test_first_sync_then_resync_starts_no_browser(self):
        stats = self.syncer("chromium").run([COURSE])
        self.assertEqual(stats, {"new": 3, "updated": 0, "unchanged": 0, "failed": 1, "submitted": 0})
        self.assertEqual(tree(self.root), EXPECTED)
        [edge] = FakeSession.instances
        self.assertTrue(edge.closed)
        # the Form is never fetched; "locked" gets no answer in pieces, then as a browser download
        self.assertEqual(len(edge.urls), 5)
        self.assertIn("https://drive.usercontent.google.com/download?id=f1&export=download&confirm=t"
                      "&authuser=student%40ewu.edu.bd", edge.urls)
        self.assertTrue(all("authuser=student%40ewu.edu.bd" in u for u in edge.urls))
        m = self.manifest()
        self.assertEqual(m["files"]["w1:f3"], {
            "path": f"{W(COURSE['name'])}/Assignments/2026-09-05 Lab 1/Lab sheet.docx",
            "itemUpdateTime": "2026-09-05T09:00:00Z"})
        self.assertEqual(m["failed"], {"m1:locked": "2026-09-01T08:00:00Z"})
        notes = self.root / W(COURSE["name"]) / "Materials/2026-09-01 Lecture 1/notes.pdf"
        self.assertEqual(notes.read_bytes(), b"edge f1")
        self.assertEqual(int(notes.stat().st_mtime), int(core.parse_time("2026-09-01T08:00:00Z").timestamp()))

        stats = self.syncer("chromium").run([COURSE])
        self.assertEqual(stats, {"new": 0, "updated": 0, "unchanged": 3, "failed": 1, "submitted": 0})
        self.assertEqual(len(FakeSession.instances), 1)  # re-sync opened nothing

    def test_changed_post_is_downloaded_again_in_place(self):
        self.syncer("chromium").run([COURSE])
        with mock.patch.dict(WORK[0], {"updateTime": "2026-09-06T10:00:00Z"}):
            stats = self.syncer("chromium").run([COURSE])
        self.assertEqual((stats["updated"], stats["new"]), (1, 0))
        self.assertEqual(tree(self.root), EXPECTED)

    def test_parallel_downloads(self):
        os.environ["CLASSROOM_SYNC_BROWSER_PARALLEL"] = "3"
        s = self.syncer("chromium")
        self.assertEqual(s.parallel, 3)
        self.assertEqual(s.run([COURSE]), {"new": 3, "updated": 0, "unchanged": 0, "failed": 1, "submitted": 0})
        self.assertEqual(tree(self.root), EXPECTED)
        [edge] = FakeSession.instances
        self.assertEqual((len(edge.urls), edge.closed), (5, True))
        for value, want in (("99", 4), ("zero", 1), ("0", 1)):
            os.environ["CLASSROOM_SYNC_BROWSER_PARALLEL"] = value
            self.assertEqual(self.syncer("chromium").parallel, want)
        s = self.syncer("chromium", connections=8, speed_limit=500)  # the GUI settings
        self.assertEqual((s.connections, s.speed_limit), (8, 500 * 1024))
        os.environ["CLASSROOM_SYNC_CONNECTIONS"] = "99"  # env wins, clamped
        self.assertEqual(self.syncer("chromium", connections=8).connections, 16)

    def test_browser_path_setting_and_snap_warning(self):
        logs, asked = [], []

        def find(preferred=""):
            asked.append(preferred)
            return "chromium", "/snap/bin/chromium"

        with mock.patch.object(cb, "find_browser", find):
            core.Syncer(fake_classroom(), FakeDrive(blocked=True), self.root, mode="chromium",
                        email=EMAIL, log=logs.append, browser_path="/snap/bin/chromium").run([COURSE])
        self.assertEqual((asked, FakeSession.instances[0].exe), (["/snap/bin/chromium"], "/snap/bin/chromium"))
        self.assertTrue(any("snap/flatpak" in line for line in logs), logs)
        self.assertTrue(any("Starting Chromium (hidden): /snap/bin/chromium" in line for line in logs))

    def test_failed_files_are_retried_a_day_later_with_googles_reason(self):
        REFUSED["locked"] = "Too many users have viewed or downloaded this file recently."
        self.addCleanup(REFUSED.clear)
        self.root.mkdir(parents=True)
        (self.root / core.MANIFEST_NAME).write_text(  # an older build's failure: no failed_at
            json.dumps({"failed": {"locked": "2026-09-01T08:00:00Z"}}), encoding="utf-8")
        logs = []

        def run():
            return core.Syncer(fake_classroom(), FakeDrive(blocked=True), self.root, mode="chromium",
                               email=EMAIL, log=logs.append).run([COURSE])

        self.assertEqual(run()["failed"], 1)
        self.assertTrue(any("id=locked" in u for u in FakeSession.instances[0].urls))  # tried again
        self.assertIn("    ! Exam key.pdf: Google refused: Too many users have viewed or downloaded "
                      "this file recently.", logs)
        self.assertEqual(run(), {"new": 0, "updated": 0, "unchanged": 3, "failed": 1, "submitted": 0})
        self.assertEqual(len(FakeSession.instances), 1)  # skipped today: no browser started
        m = self.manifest()
        m["failed_at"]["m1:locked"] -= 2 * 86400
        (self.root / core.MANIFEST_NAME).write_text(json.dumps(m), encoding="utf-8")
        run()
        self.assertTrue(any("id=locked" in u for u in FakeSession.instances[1].urls))  # a day later

    def test_not_signed_in_stops_without_marking_files_failed(self):
        FakeSession.signed_in = False
        with self.assertRaises(cb.NotSignedIn):
            self.syncer("chromium").run([COURSE])
        [edge] = FakeSession.instances
        self.assertEqual((edge.urls, edge.closed), ([], True))
        self.assertEqual(self.manifest().get("failed", {}), {})

    def test_three_failures_at_start_abort(self):
        with mock.patch.dict(FILENAMES, clear=True):
            with self.assertRaisesRegex(core.SetupError, "Sign in to Google for downloads"):
                self.syncer("chromium").run([COURSE])
        self.assertTrue(FakeSession.instances[0].closed)

    def test_stop_closes_browser(self):
        stop = threading.Event()
        real = FakeSession.download

        def download(edge, url, stop_event=None):
            stop.set()
            return real(edge, url, stop_event)

        with mock.patch.object(FakeSession, "download", download):
            with self.assertRaises(core.SyncCancelled):
                self.syncer("chromium", stop_event=stop).run([COURSE])
        self.assertTrue(FakeSession.instances[0].closed)


class FallbackTest(SyncTestBase):
    def test_blocked_drive_switches_to_chromium(self):
        switched = []
        s = self.syncer("auto", on_mode_switch=switched.append)
        self.assertEqual(s.run([COURSE])["new"], 3)
        self.assertEqual((s.mode, switched), ("chromium", ["chromium"]))
        self.assertEqual(len(FakeSession.instances), 1)  # the sign-in check's session is reused

    def test_blocked_drive_and_not_signed_in(self):
        FakeSession.signed_in, switched = False, []
        with self.assertRaises(cb.NotSignedIn):
            self.syncer("auto", on_mode_switch=switched.append).run([COURSE])
        self.assertEqual(switched, [])
        self.assertTrue(FakeSession.instances[0].closed)

    def test_no_chromium_browser_uses_default_browser(self):
        switched = []
        with mock.patch.object(cb, "find_browser", side_effect=cb.NoBrowser("none")):
            s = self.syncer("auto", on_mode_switch=switched.append)
            s.run([])
        self.assertEqual((s.mode, switched, FakeSession.instances), ("browser", ["browser"], []))

    def test_explicit_api_mode_does_not_fall_back(self):
        with self.assertRaises(core.DriveBlocked):
            self.syncer("api").run([COURSE])

    def test_auto_keeps_api_when_drive_works(self):
        s = self.syncer("auto", FakeDrive())
        s.run([])
        self.assertEqual(s.mode, "api")

    def test_env_mode_override(self):
        self.assertEqual(self.syncer("edge").mode, "chromium")  # old name still accepted
        os.environ["CLASSROOM_SYNC_MODE"] = "Edge"
        drive = FakeDrive(blocked=True)
        s = self.syncer("api", drive)
        s.run([])
        self.assertEqual((s.mode, drive.about_calls, FakeSession.instances), ("chromium", 0, []))
        os.environ["CLASSROOM_SYNC_MODE"] = "playwright"
        with self.assertRaisesRegex(core.SetupError, "CLASSROOM_SYNC_MODE"):
            self.syncer("auto").run([])


def sub_file(fid, title, link=None):  # a submission attachment: driveFile is not wrapped as in materials
    return {"driveFile": {"id": fid, "title": title,
                          "alternateLink": link or f"https://drive.google.com/file/d/{fid}/view"}}


def turned_in_at(ts):
    return {"stateHistory": {"state": "TURNED_IN", "stateTimestamp": ts}}


TURNED = "2026-03-10T10:00:00Z"
DP = "Assignment 1: Dynamic Programming"
# f1 (notes.pdf) is a material of two posts AND one of my turned-in files
SUB_MATERIALS = MATERIALS + [
    {"id": "m3", "title": "Lecture 1 again", "creationTime": "2026-09-15T08:00:00Z",
     "updateTime": "2026-09-15T08:00:00Z",
     "materials": [drive_file("f1", "notes.pdf", "https://drive.google.com/file/d/f1/view")]}]
SUB_WORK = WORK + [
    {"id": "w2", "title": DP, "creationTime": "2026-03-06T08:00:00Z", "updateTime": "2026-03-06T08:00:00Z",
     "maxPoints": 10, "materials": [drive_file("t1", "Assignment 1-DP.docx",
                                               "https://drive.google.com/file/d/t1/view")]},
    {"id": "w3", "title": "Quiz 1", "creationTime": "2026-03-07T08:00:00Z", "updateTime": "2026-03-07T08:00:00Z",
     "maxPoints": 10, "workType": "SHORT_ANSWER_QUESTION"},
    {"id": "w4", "title": "Lab 2", "creationTime": "2026-03-08T08:00:00Z", "updateTime": "2026-03-08T08:00:00Z"},
]
SUBS = [
    {"courseWorkId": "w2", "state": "TURNED_IN", "late": True, "updateTime": "2026-03-10T10:00:05Z",
     "alternateLink": "https://classroom.google.com/c/x/a/w2/submissions/me",
     "submissionHistory": [{"stateHistory": {"state": "CREATED", "stateTimestamp": "2026-03-06T09:00:00Z"}},
                           turned_in_at("2026-03-09T10:00:00Z"),
                           {"stateHistory": {"state": "RECLAIMED_BY_STUDENT",
                                             "stateTimestamp": "2026-03-09T11:00:00Z"}},
                           turned_in_at(TURNED)],
     "assignmentSubmission": {"attachments": [
         sub_file("s1", "main.cpp"), sub_file("s2", "lab3.zip"),
         sub_file("s3", "Report draft", "https://docs.google.com/document/d/s3/edit"),
         sub_file("f1", "notes.pdf"),
         {"link": {"url": "https://github.com/me/dp", "title": "My repo"}}]}},
    {"courseWorkId": "w3", "state": "RETURNED", "assignedGrade": 8, "updateTime": "2026-03-12T10:00:00Z",
     "submissionHistory": [turned_in_at("2026-03-07T09:00:00Z")],
     "shortAnswerSubmission": {"answer": "O(n log n)"}},
    {"courseWorkId": "w4", "state": "CREATED", "updateTime": "2026-03-08T09:00:00Z",
     "assignmentSubmission": {"attachments": [sub_file("s4", "draft.py")]}},
]
C = W(COURSE["name"])
DP_DIR = f"{C}/Assignments/2026-03-06 {W(DP)}"
SUB_EXPECTED = EXPECTED | {
    f"{C}/Materials/2026-09-15 Lecture 1 again/notes.pdf",
    f"{DP_DIR}/Assignment 1-DP.docx",
    f"{DP_DIR}/Turned in/main.cpp", f"{DP_DIR}/Turned in/lab3.zip",
    f"{DP_DIR}/Turned in/Report draft.docx", f"{DP_DIR}/Turned in/notes.pdf",
}


class SubmissionTest(SyncTestBase):
    """My own turned-in work → "Turned in/", the "## My submission" section, per-post manifest keys."""

    def setUp(self):
        super().setUp()
        subs = json.loads(json.dumps(SUBS))  # tests change them
        for p in (mock.patch.dict(globals(), MATERIALS=SUB_MATERIALS, WORK=SUB_WORK,
                                  SUB_PAGES=[subs[:1], subs[1:]]),):  # two pages
            p.start()
            self.addCleanup(p.stop)
        self.subs = subs

    def run_sync(self, mode, **kw):
        logs = []
        drive = FakeDrive() if mode == "api" else FakeDrive(blocked=True)
        stats = core.Syncer(fake_classroom(), drive, self.root, mode=mode, email=EMAIL,
                            log=logs.append, **kw).run([COURSE])
        return stats, logs

    def test_turned_in_work_both_modes(self):
        for mode in ("api", "chromium"):
            with self.subTest(mode=mode):
                self.root = Path(tempfile.mkdtemp(dir=TMP)) / "Classroom"
                FakeSession.instances.clear()
                SUB_CALLS.clear()
                stats, logs = self.run_sync(mode)
                self.assertEqual(tree(self.root), SUB_EXPECTED)  # CREATED (Lab 2) skipped: no drafts
                # one paged call per course for all assignments
                self.assertEqual(len(SUB_CALLS), 2)
                self.assertTrue(all(c == {"courseId": "c1", "courseWorkId": "-", "userId": "me",
                                          "pageSize": 100} for c in SUB_CALLS), SUB_CALLS)
                self.assertEqual((stats["new"], stats["submitted"]), (9, 4))
                self.assertIn("    ↑ my file: main.cpp", logs)
                mine = self.root / DP_DIR / "Turned in"
                self.assertEqual(int((mine / "main.cpp").stat().st_mtime),
                                 int(core.parse_time(TURNED).timestamp()))  # the latest turn-in
                # three separate copies of f1, with their own manifest keys
                files = self.manifest()["files"]
                self.assertEqual({k for k in files if k.endswith(":f1")}, {"m1:f1", "m3:f1", "w2:sub:f1"})
                self.assertEqual(files["w2:sub:s3"]["path"], f"{DP_DIR}/Turned in/Report draft.docx")

                info = (self.root / DP_DIR / "_info.md").read_text(encoding="utf-8")
                local = core.parse_time(TURNED).astimezone()
                for text in ("## My submission", "- State: Turned in", f"- Turned in: {local:%Y-%m-%d %H:%M}",
                             "- Late", "- Open my submission: https://classroom.google.com/c/x/a/w2/submissions/me",
                             "  - Turned in/main.cpp", "  - Turned in/Report draft.docx",
                             "  - [My repo](https://github.com/me/dp)"):
                    self.assertIn(text, info)
                quiz = (self.root / C / "Assignments/2026-03-07 Quiz 1/_info.md").read_text(encoding="utf-8")
                for text in ("- State: Returned", "- Grade: 8 / 10", "- My answer: O(n log n)"):
                    self.assertIn(text, quiz)
                lab2 = (self.root / C / "Assignments/2026-03-08 Lab 2/_info.md").read_text(encoding="utf-8")
                self.assertIn("- State: Not turned in", lab2)
                self.assertIn("[draft.py (open online)](https://drive.google.com/file/d/s4/view)", lab2)

                stats, _ = self.run_sync(mode)  # second sync: nothing downloaded
                self.assertEqual((stats["new"], stats["updated"], stats["submitted"]), (0, 0, 0))
                self.assertLessEqual(len(FakeSession.instances), 1)  # no browser started again

    def test_drafts_then_turned_in(self):
        self.run_sync("chromium", drafts=True)
        lab2 = f"{C}/Assignments/2026-03-08 Lab 2/Turned in"
        self.assertIn(f"{lab2}/_not turned in yet/draft.py", tree(self.root))
        self.subs[2].update(state="TURNED_IN", updateTime="2026-03-11T08:00:00Z",
                            submissionHistory=[turned_in_at("2026-03-11T08:00:00Z")])
        stats, _ = self.run_sync("chromium", drafts=True)
        self.assertEqual((stats["new"], stats["submitted"]), (1, 1))
        self.assertTrue({f"{lab2}/draft.py", f"{lab2}/_not turned in yet/draft.py"} <= tree(self.root))

    def test_submissions_off_and_env(self):
        self.run_sync("chromium", submissions=False)
        self.assertFalse(any("Turned in" in p for p in tree(self.root)))
        self.assertEqual(SUB_CALLS, [])
        os.environ.update(CLASSROOM_SYNC_SUBMISSIONS="0", CLASSROOM_SYNC_DRAFTS="1")
        s = self.syncer("chromium", submissions=True, drafts=False)
        self.assertEqual((s.submissions, s.drafts), (False, True))
        os.environ.update(CLASSROOM_SYNC_SUBMISSIONS="1", CLASSROOM_SYNC_DRAFTS="junk")
        s = self.syncer("chromium", submissions=False, drafts=False)
        self.assertEqual((s.submissions, s.drafts), (True, False))

    def test_resubmitted_with_other_files_keeps_the_old_ones(self):
        self.run_sync("chromium")
        self.subs[0].update(updateTime="2026-03-15T08:00:00Z",
                            assignmentSubmission={"attachments": [sub_file("s5", "main.cpp")]})
        self.run_sync("chromium")
        mine = self.root / DP_DIR / "Turned in"
        self.assertEqual((mine / "main.cpp").read_bytes(), b"edge s1")  # never overwritten
        self.assertEqual((mine / "main (2).cpp").read_bytes(), b"edge s5")
        self.assertTrue((mine / "lab3.zip").exists())
        info = (self.root / DP_DIR / "_info.md").read_text(encoding="utf-8")
        self.assertIn("  - Turned in/main (2).cpp", info)
        self.assertNotIn("  - Turned in/lab3.zip", info)

    def test_missing_own_file_is_remembered_until_the_submission_changes(self):
        REFUSED["gone"] = "Sorry, the file you have requested does not exist."
        self.addCleanup(REFUSED.clear)
        self.subs[0]["assignmentSubmission"]["attachments"].append(sub_file("gone", "old.c"))
        _, logs = self.run_sync("chromium")
        self.assertIn("    ! old.c: Google refused: Sorry, the file you have requested does not exist.", logs)
        m = self.manifest()
        self.assertEqual(m["failed"]["w2:sub:gone"], "2026-03-10T10:00:05Z")
        m["failed_at"]["w2:sub:gone"] -= 2 * 86400  # a day later: still not retried
        (self.root / core.MANIFEST_NAME).write_text(json.dumps(m), encoding="utf-8")
        stats, logs = self.run_sync("chromium")
        self.assertEqual((stats["failed"], len(FakeSession.instances)), (2, 1))  # + "locked"; no browser
        self.subs[0]["updateTime"] = "2026-03-16T08:00:00Z"
        self.run_sync("chromium")
        self.assertTrue(any("id=gone" in u for u in FakeSession.instances[-1].urls))

    def test_old_manifest_keys_are_migrated_without_downloads(self):
        for mode in ("api", "chromium"):
            with self.subTest(mode=mode), mock.patch.dict(globals(), MATERIALS=SUB_MATERIALS[:-1], WORK=SUB_WORK[:1],
                                                          SUB_PAGES=[]):
                self.root = Path(tempfile.mkdtemp(dir=TMP)) / "Classroom"
                FakeSession.instances.clear()
                self.run_sync(mode)
                m = self.manifest()
                for table in ("files", "failed", "failed_at"):  # how an older build wrote them
                    m[table] = {k.split(":")[-1]: v for k, v in m.get(table, {}).items()}
                (self.root / core.MANIFEST_NAME).write_text(json.dumps(m), encoding="utf-8")
                stats, _ = self.run_sync(mode)
                self.assertEqual(stats, {"new": 0, "updated": 0, "unchanged": 3, "failed": 1, "submitted": 0})
                self.assertLessEqual(len(FakeSession.instances), 1)  # chromium: no browser for the re-sync
                m = self.manifest()
                self.assertEqual(set(m["files"]), {"m1:f1", "m2:f2", "w1:f3"})
                if mode == "chromium":
                    self.assertEqual(set(m["failed"]), {"m1:locked"})

    def test_old_duplicate_entry_goes_to_its_own_post(self):
        """The bug: f1 in two posts had one entry. After migration the post holding the file keeps it."""
        self.root.mkdir(parents=True)
        lec1 = f"{C}/Materials/2026-09-01 Lecture 1"
        (self.root / lec1).mkdir(parents=True)
        (self.root / lec1 / "notes.pdf").write_bytes(b"old")
        (self.root / core.MANIFEST_NAME).write_text(json.dumps({
            "items": {"m1": lec1, "m3": f"{C}/Materials/2026-09-15 Lecture 1 again"},
            "files": {"f1": {"path": f"{lec1}/notes.pdf", "itemUpdateTime": "2026-09-15T08:00:00Z"}}}),
            encoding="utf-8")
        self.run_sync("chromium", submissions=False)
        self.assertEqual((self.root / lec1 / "notes.pdf").read_bytes(), b"old")  # not fetched again
        self.assertEqual(self.manifest()["files"]["m1:f1"]["path"], f"{lec1}/notes.pdf")
        self.assertIn(f"{C}/Materials/2026-09-15 Lecture 1 again/notes.pdf", tree(self.root))


def pump(win, cond, timeout=20):
    end = time.time() + timeout
    while time.time() < end:
        win.update()
        if cond():
            return
        time.sleep(0.02)
    log = win.log_box.get("1.0", "end") if hasattr(win, "log_box") else ""
    raise AssertionError(f"GUI never reached the expected state: {win.status_var.get()!r} {log}")


def all_children(w):
    for c in w.winfo_children():
        yield c
        yield from all_children(c)


class GuiTest(SyncTestBase):
    @classmethod
    def setUpClass(cls):
        try:
            import app
        except ImportError as e:  # no tkinter
            raise unittest.SkipTest(str(e))
        cls.app = app

    def setUp(self):
        super().setUp()
        self.settings_path = core.config_dir() / "settings.json"
        self.settings_path.unlink(missing_ok=True)
        shutil.rmtree(cb.profile_dir(), ignore_errors=True)  # other tests may have made one

    def test_settings_migration(self):
        for saved, want in (({"browser_mode": True}, "browser"), ({"browser_mode": False}, "auto"),
                            ({}, "auto"), ({"browser_mode": True, "download_method": "edge"}, "chromium"),
                            ({"download_method": "chromium"}, "chromium")):
            self.settings_path.write_text(json.dumps(saved))
            self.assertEqual(self.app.Settings()["download_method"], want, saved)

    def test_gui_flow(self):
        app, asked = self.app, []

        def askyesno(title, msg, **kw):
            asked.append(msg)
            return msg.startswith("Also remove")

        self.settings_path.write_text(json.dumps({"output": str(self.root)}))
        with mock.patch.multiple(core, client_secrets_path=lambda: Path("credentials.json"),
                                 get_credentials=lambda interactive=True: object(),
                                 build_services=lambda creds: (fake_classroom(), FakeDrive(blocked=True)),
                                 account_email=lambda *a: EMAIL,
                                 list_courses=lambda classroom, archived=False: [COURSE]), \
                mock.patch.multiple(app.messagebox, showinfo=mock.DEFAULT, showwarning=mock.DEFAULT,
                                    showerror=mock.DEFAULT, askyesno=askyesno) as boxes, \
                mock.patch.object(cb, "open_sign_in", lambda preferred="": "brave"):
            a = app.App()
            try:
                pump(a, lambda: a.courses and not a._working())
                self.assertEqual((a.account_lbl.cget("text"), a.method_var.get()), (EMAIL, "Automatic"))
                self.assertEqual(a.browser_lbl.cget("text"), "Using Brave")
                self.assertEqual(a.signin_lbl.cget("text"), "✗ not signed in")  # no profile yet

                # Automatic + Drive blocked → built-in browser, setting saved, files downloaded
                a.start_sync()
                pump(a, lambda: a.status_var.get().startswith("Done") and not a._working())
                self.assertEqual(a.settings["download_method"], "chromium")
                self.assertEqual(a.method_var.get(), app.METHODS["chromium"])
                self.assertEqual(a.signin_lbl.cget("text"), "✓ signed in")
                self.assertEqual(a.settings["signed_in_browser"], "brave")
                self.assertEqual(tree(self.root), EXPECTED)

                # profile signed out → sync stops, ✗, the user is offered the sign-in window
                FakeSession.signed_in = False
                a.out_var.set(str(Path(tempfile.mkdtemp(dir=TMP))))
                a.start_sync()
                pump(a, lambda: "✗" in a.signin_lbl.cget("text") and not a._working())
                self.assertIn("Open the sign-in window now?", asked[-1])
                self.assertEqual(a.settings["signed_in_browser"], "")

                # sign-in button: check runs in the worker thread, then ✓ (remembered for next start)
                FakeSession.signed_in = True
                a.browser_sign_in()
                pump(a, lambda: a.signin_lbl.cget("text") == "✓ signed in" and not a._working())
                cb.profile_dir("brave").mkdir(parents=True, exist_ok=True)
                a._refresh_browser()
                self.assertEqual(a.signin_lbl.cget("text"), "✓ signed in")

                # Connections / Speed limit: clamped, junk ignored, saved, and given to the Syncer
                a.conn_var.set("99")
                a.speed_var.set("fast")
                a._save_limits()
                self.assertEqual((a.conn_var.get(), a.speed_var.get()), ("16", "0"))
                a.speed_var.set("500")  # typed, no Enter: Sync now still picks it up
                a.opt_vars["include_drafts"].set(True)  # the "Also save attached but not turned in" box
                a._opt_changed("include_drafts", a.opt_vars["include_drafts"])
                seen, real = {}, core.Syncer
                with mock.patch.object(core, "Syncer", lambda *args, **kw: seen.update(kw) or real(*args, **kw)):
                    a.start_sync()
                    pump(a, lambda: not a._working())
                self.assertEqual((seen["connections"], seen["speed_limit"]), (16, 500))
                self.assertEqual((seen["submissions"], seen["drafts"]), (True, True))
                saved = json.loads(self.settings_path.read_text())
                self.assertEqual((saved["connections"], saved["speed_limit"]), (16, 500))

                # Choose browser…: Firefox refused, a Chromium browser saved
                with mock.patch.object(app.filedialog, "askopenfilename",
                                       return_value="C:/Program Files/Mozilla Firefox/firefox.exe"):
                    a.choose_browser()
                self.assertIn("Firefox", boxes["showerror"].call_args[0][1])
                self.assertEqual(a.settings["browser_path"], "")
                with mock.patch.object(app.filedialog, "askopenfilename", return_value=BRAVE_EXE):
                    a.choose_browser()
                self.assertEqual(Path(a.settings["browser_path"]), Path(BRAVE_EXE))

                # the combobox choice is saved
                combo = next(w for w in all_children(a) if isinstance(w, app.ttk.Combobox)
                             and str(w.cget("textvariable")) == str(a.method_var))
                a.method_var.set(app.METHODS["browser"])
                combo.event_generate("<<ComboboxSelected>>")
                a.update()
                self.assertEqual(json.loads(self.settings_path.read_text())["download_method"], "browser")

                # Sign out also offers to delete the browser profiles
                a.sign_out()
                self.assertFalse(cb.profile_dir().exists())
                self.assertEqual(a.signin_lbl.cget("text"), "✗ not signed in")
            finally:
                a.destroy()

if __name__ == "__main__":
    unittest.main()
