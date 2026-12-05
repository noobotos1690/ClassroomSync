"""
classroom_core — engine that mirrors Google Classroom courses to local folders.

    <root>/<Course name>/Materials/<YYYY-MM-DD Title>/<attachments>, _info.md
    <root>/<Course name>/Assignments/<YYYY-MM-DD Title>/<attachments>, _info.md
    <root>/<Course name>/Assignments/<YYYY-MM-DD Title>/Turned in/<my own files>
    <root>/<Course name>/Announcements/...         (optional)

Used by the GUI (app.py); can also be run directly as a CLI.
"""

from __future__ import annotations

import io
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time
import webbrowser
from urllib.parse import quote
from datetime import datetime, timezone
from pathlib import Path
from typing import Callable

from google.auth.exceptions import RefreshError
from google.auth.transport.requests import Request
from google.oauth2.credentials import Credentials
from google_auth_oauthlib.flow import InstalledAppFlow
from googleapiclient.discovery import build
from googleapiclient.errors import HttpError
from googleapiclient.http import MediaIoBaseDownload

# Google answers with legacy alias names for some Classroom scopes
# (coursework.me.readonly -> student-submissions.me.readonly); without this,
# oauthlib treats the renamed scope as an error and sign-in fails.
os.environ.setdefault("OAUTHLIB_RELAX_TOKEN_SCOPE", "1")

APP_NAME = "ClassroomSync"
IS_WINDOWS = os.name == "nt"

SCOPES = [
    "https://www.googleapis.com/auth/classroom.courses.readonly",
    "https://www.googleapis.com/auth/classroom.coursework.me.readonly",
    "https://www.googleapis.com/auth/classroom.courseworkmaterials.readonly",
    "https://www.googleapis.com/auth/classroom.announcements.readonly",
    "https://www.googleapis.com/auth/drive.readonly",
    # e-mail is needed to tell the browser which Google account to use (authuser=)
    "openid",
    "https://www.googleapis.com/auth/userinfo.email",
]

MANIFEST_NAME = ".classroom-sync.json"
MODES = ("auto", "api", "chromium", "browser")  # auto = API, falling back when Drive is blocked
MODE_ALIASES = {"edge": "chromium"}  # the Edge-only first version of the CDP mode
FOLDER_MIME = "application/vnd.google-apps.folder"
SHORTCUT_MIME = "application/vnd.google-apps.shortcut"

EXPORTS = {
    "office": {
        "application/vnd.google-apps.document": (
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document", ".docx"),
        "application/vnd.google-apps.spreadsheet": (
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", ".xlsx"),
        "application/vnd.google-apps.presentation": (
            "application/vnd.openxmlformats-officedocument.presentationml.presentation", ".pptx"),
        "application/vnd.google-apps.drawing": ("application/pdf", ".pdf"),
    },
    "pdf": {m: ("application/pdf", ".pdf") for m in (
        "application/vnd.google-apps.document",
        "application/vnd.google-apps.spreadsheet",
        "application/vnd.google-apps.presentation",
        "application/vnd.google-apps.drawing",
    )},
}

SUBMITTED_DIR = "Turned in"            # my own work, inside the assignment's folder
DRAFTS_DIR = "_not turned in yet"      # inside SUBMITTED_DIR, only with drafts=True
SUB_STATES = {"TURNED_IN": "Turned in", "RETURNED": "Returned"}  # anything else: "Not turned in"

WIN_RESERVED = {"CON", "PRN", "AUX", "NUL", *(f"COM{i}" for i in range(1, 10)),
                *(f"LPT{i}" for i in range(1, 10))}


class SetupError(Exception):
    """Something the user must fix (missing credentials file, sign-in failed...)."""


class DriveBlocked(SetupError):
    """The Workspace admin disabled Drive API access for third-party apps."""


class SyncCancelled(Exception):
    pass


# ───────────────────────── paths ─────────────────────────

def resource_path(name: str) -> Path:
    """File bundled inside the PyInstaller exe, or next to this script."""
    base = getattr(sys, "_MEIPASS", None) or Path(__file__).resolve().parent
    return Path(base) / name


def config_dir() -> Path:
    if IS_WINDOWS:
        base = Path(os.environ.get("APPDATA", Path.home() / "AppData" / "Roaming"))
    else:
        base = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config"))
    d = base / APP_NAME
    d.mkdir(parents=True, exist_ok=True)
    return d


def desktop_dir() -> Path:
    if IS_WINDOWS:
        try:  # real Desktop, including OneDrive-redirected ones
            import ctypes
            buf = ctypes.create_unicode_buffer(1024)
            if ctypes.windll.shell32.SHGetFolderPathW(None, 0x0010, None, 0, buf) == 0 and buf.value:
                return Path(buf.value)
        except Exception:
            pass
    else:
        try:
            out = subprocess.run(["xdg-user-dir", "DESKTOP"], capture_output=True, text=True, timeout=5)
            if out.returncode == 0 and Path(out.stdout.strip()).is_dir():
                return Path(out.stdout.strip())
        except (OSError, subprocess.SubprocessError):
            pass
    return Path.home() / "Desktop"


def default_output_dir() -> Path:
    return desktop_dir() / "Classroom"


def client_secrets_path() -> Path | None:
    """User-chosen credentials.json in the config dir wins over one bundled in the exe."""
    for p in (config_dir() / "credentials.json", resource_path("credentials.json")):
        if p.exists():
            return p
    return None


# ───────────────────────── helpers ─────────────────────────

def sanitize(name: str, max_len: int = 120, windows: bool = IS_WINDOWS) -> str:
    """Keep the Classroom title, replacing only characters the filesystem rejects."""
    # Swap forbidden characters for look-alikes so the name still reads the same.
    lookalike = {":": "꞉", "?": "？", "*": "＊", '"': "”", "<": "‹",
                 ">": "›", "|": "｜", "\\": "⧵", "/": "⁄"}
    bad = r'[<>:"/\\|?*]' if windows else r"/"
    name = re.sub(bad, lambda m: lookalike[m.group()], name or "")
    name = re.sub(r"[\x00-\x1f]", " ", name)
    name = re.sub(r"\s+", " ", name).strip()
    name = name[:max_len].rstrip(". ") or "untitled"
    if windows and name.split(".")[0].upper() in WIN_RESERVED:
        name = "_" + name
    return name


def parse_time(ts: str | None) -> datetime:
    if not ts:
        return datetime.now(timezone.utc)
    return datetime.fromisoformat(ts.replace("Z", "+00:00"))


def set_mtime(path: Path, when: datetime) -> None:
    try:
        t = when.timestamp()
        os.utime(path, (t, t))
    except OSError:
        pass


def env_number(name: str, default: float) -> float:
    try:
        return float(os.environ.get(name, "") or default)
    except ValueError:
        return default


def list_all(method, key: str, **kwargs) -> list:
    items, token = [], None
    while True:
        resp = method(pageToken=token, pageSize=100, **kwargs).execute()
        items.extend(resp.get(key, []))
        token = resp.get("nextPageToken")
        if not token:
            return items


# ───────────────────────── auth ─────────────────────────

def _ensure_std_streams() -> None:
    # A windowed (no-console) exe has sys.stdout/stderr = None; the OAuth
    # local server writes to them and would crash.
    if sys.stdout is None:
        sys.stdout = open(os.devnull, "w")
    if sys.stderr is None:
        sys.stderr = open(os.devnull, "w")


def token_path() -> Path:
    return config_dir() / "token-v2.json"


def get_credentials(interactive: bool = True) -> Credentials:
    _ensure_std_streams()
    creds = None
    tp = token_path()
    if tp.exists():
        try:
            creds = Credentials.from_authorized_user_file(str(tp), SCOPES)
        except (ValueError, json.JSONDecodeError):
            creds = None

    if creds and creds.expired and creds.refresh_token:
        try:
            creds.refresh(Request())
        except RefreshError:
            creds = None

    if not creds or not creds.valid:
        if not interactive:
            raise SetupError("Not signed in.")
        secrets = client_secrets_path()
        if not secrets:
            raise SetupError("No Google OAuth client (credentials.json) configured.")
        flow = InstalledAppFlow.from_client_secrets_file(str(secrets), SCOPES)
        try:
            creds = flow.run_local_server(
                port=0, prompt="consent", timeout_seconds=300,
                authorization_prompt_message="",
                success_message="Signed in! You can close this tab and go back to Classroom Sync.",
            )
        except Exception as e:  # timeout, user closed tab, blocked by admin...
            raise SetupError(
                "Google sign-in did not complete.\n\nIf Google showed \"Access blocked\" or "
                "\"admin_policy_enforced\", your university's Google admin blocks this app.\n\n"
                f"Details: {e}") from e
        if not creds:
            raise SetupError("Google sign-in did not complete (timed out after 5 minutes).")
        # Google lets users untick permissions; without Drive nothing downloads.

    tp.write_text(creds.to_json())
    try:
        tp.chmod(0o600)
    except OSError:
        pass
    return creds


def sign_out() -> None:
    token_path().unlink(missing_ok=True)


def build_services(creds):
    classroom = build("classroom", "v1", credentials=creds, cache_discovery=False)
    drive = build("drive", "v3", credentials=creds, cache_discovery=False)
    return classroom, drive


def account_email(creds, drive=None) -> str:
    try:  # works even when Drive is blocked by the university
        from google.auth.transport.requests import AuthorizedSession
        r = AuthorizedSession(creds).get("https://openidconnect.googleapis.com/v1/userinfo", timeout=15)
        if r.ok and r.json().get("email"):
            return r.json()["email"]
    except Exception:
        pass
    try:
        return drive.about().get(fields="user(emailAddress)").execute()["user"]["emailAddress"]
    except Exception:
        return ""


def downloads_dir() -> Path:
    if IS_WINDOWS:
        try:
            import winreg
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER,
                                r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders") as k:
                v, _ = winreg.QueryValueEx(k, "{374DE290-123F-4565-9164-39C4925E467B}")
                p = Path(os.path.expandvars(v))
                if p.is_dir():
                    return p
        except OSError:
            pass
    else:
        try:
            out = subprocess.run(["xdg-user-dir", "DOWNLOAD"], capture_output=True, text=True, timeout=5)
            if out.returncode == 0 and Path(out.stdout.strip()).is_dir():
                return Path(out.stdout.strip())
        except (OSError, subprocess.SubprocessError):
            pass
    return Path.home() / "Downloads"


def list_courses(classroom, include_archived: bool = False) -> list[dict]:
    states = ["ACTIVE"] + (["ARCHIVED"] if include_archived else [])
    courses = list_all(classroom.courses().list, "courses", studentId="me", courseStates=states)
    return sorted(courses, key=lambda c: c["name"].lower())


def course_folder_names(courses: list[dict]) -> dict[str, str]:
    """course id -> folder name (course name; section added only on duplicates)."""
    names = [c["name"] for c in courses]
    out = {}
    for c in courses:
        label = c["name"]
        if names.count(label) > 1 and c.get("section"):
            label = f"{label} - {c['section']}"
        out[c["id"]] = label
    return out


def http_error_info(e: HttpError) -> tuple[str, str]:
    """(machine reason, human message) from a Google API error."""
    reason, message = "", str(e)
    try:
        err = json.loads(e.content.decode("utf-8", "replace")).get("error", {})
        message = err.get("message", message)
        for d in err.get("errors", []) + err.get("details", []):
            reason = reason or d.get("reason", "")
    except (ValueError, AttributeError):
        pass
    return reason, message


def explain_drive_error(e: HttpError) -> str:
    reason, msg = http_error_info(e)
    low = (reason + " " + msg).lower()
    if "accessnotconfigured" in low or "service_disabled" in low or "has not been used" in low \
            or "is disabled" in low:
        link = re.search(r"https://console\.developers\.google\.com/\S+", msg)
        return ("The Google Drive API is not enabled in your Google Cloud project.\n\n"
                "Cloud Console → APIs & Services → Library → “Google Drive API” → Enable, "
                "wait 1–2 minutes, then Sync again."
                + (f"\n\nDirect link:\n{link.group().rstrip('.')}" if link else ""))
    if "insufficient" in low or "scope" in low:
        return ("The Google Drive permission wasn't granted.\n\n"
                "Click “Sign out”, sign in again and tick ALL checkboxes on Google's page.")
    if is_policy_block(e):
        return ("Your university's Google admin blocks Drive access for third-party apps.\n\n"
                f"Google said: {msg}")
    return f"Google Drive refused access ({e.status_code}, {reason or 'no reason'}):\n{msg}"


def is_policy_block(e: HttpError) -> bool:
    reason, msg = http_error_info(e)
    low = (reason + " " + msg).lower()
    return any(k in low for k in ("domain", "policy", "notauthorized", "disabled drive apps"))


def drive_precheck(drive) -> None:
    """Fail fast with a clear message instead of N identical per-file errors."""
    try:
        drive.about().get(fields="user(emailAddress)").execute()
    except HttpError as e:
        if is_policy_block(e):
            raise DriveBlocked(explain_drive_error(e)) from e
        raise SetupError(explain_drive_error(e)) from e


# ───────────────────── browser download mode ─────────────────────
# For university accounts whose admin disabled "Drive apps": the API can't
# fetch files, but the user's own signed-in browser can. We open each file's
# download URL in the default browser and pick the finished file up from the
# Downloads folder.

DRIVE_FILE_URL = "https://drive.usercontent.google.com/download?"
RETRY_FAILED_AFTER = 86400  # s: a file that didn't download is tried again a day later
TEMP_SUFFIXES = (".crdownload", ".part", ".partial", ".tmp", ".download", ".opdownload")
DOC_KINDS = (  # alternateLink marker, URL path, {export mode: format}
    ("/document/", "document", {"office": "docx", "pdf": "pdf"}),
    ("/spreadsheets/", "spreadsheets", {"office": "xlsx", "pdf": "pdf"}),
    ("/presentation/", "presentation", {"office": "pptx", "pdf": "pdf"}),
    ("/drawings/", "drawings", {"office": "pdf", "pdf": "pdf"}),
)


def browser_download_url(drive_file: dict, export: str, email: str = "") -> str | None:
    fid, link = drive_file["id"], drive_file.get("alternateLink", "")
    au = f"&authuser={quote(email)}" if email else ""
    if any(k in link for k in ("/forms/", "/folders/", "sites.google.", "/jamboard/")):
        return None  # can't be downloaded as a file — kept as a link
    for marker, path, fmts in DOC_KINDS:
        if marker in link:
            return f"https://docs.google.com/{path}/d/{fid}/export?format={fmts[export]}{au}"
    # Straight to Drive's file host: drive.google.com/uc redirects there but drops confirm=t,
    # so large files stopped at the "can't scan for viruses" page and never downloaded.
    return f"{DRIVE_FILE_URL}id={fid}&export=download&confirm=t{au}"


class BrowserDownloader:
    def __init__(self, folder: Path, start_timeout: float = 60, max_time: float = 1800):
        self.folder = Path(folder)
        self.start_timeout, self.max_time = start_timeout, max_time

    def _files(self) -> set[str]:
        try:
            return {p.name for p in self.folder.iterdir() if p.is_file()}
        except OSError:
            return set()

    @staticmethod
    def _is_temp(name: str) -> bool:
        low = name.lower()
        return low.endswith(TEMP_SUFFIXES) or low.startswith("unconfirmed ") or low == "desktop.ini"

    def fetch(self, url: str, stop_event: threading.Event) -> Path | None:
        """Open url in the default browser; return the completed download, or None."""
        before = self._files()
        t0 = time.time()
        webbrowser.open(url, new=2)
        seen_temp = False
        while True:
            if stop_event.is_set():
                raise SyncCancelled()
            time.sleep(0.5)
            new = self._files() - before
            temps = {n for n in new if self._is_temp(n)}
            seen_temp = seen_temp or bool(temps)
            for name in sorted(new - temps):
                # Firefox keeps an empty placeholder next to "name.part" until done
                if any(t.startswith(name) for t in temps):
                    continue
                f = self.folder / name
                try:
                    s1 = f.stat().st_size
                    time.sleep(0.8)
                    if s1 > 0 and f.stat().st_size == s1:
                        return f
                except OSError:
                    continue
            elapsed = time.time() - t0
            if (not seen_temp and elapsed > self.start_timeout) or elapsed > self.max_time:
                return None



# ───────────────────────── sync engine ─────────────────────────

class Syncer:
    def __init__(self, classroom, drive, root: Path, *,
                 export: str = "office",
                 announcements: bool = False,
                 date_prefix: bool = True,
                 dry_run: bool = False,
                 log: Callable[[str], None] = print,
                 progress: Callable[[float, str], None] | None = None,
                 stop_event: threading.Event | None = None,
                 mode: str = "auto",
                 downloads: Path | None = None,
                 email: str = "",
                 on_mode_switch: Callable[[str], None] | None = None,
                 browser_path: str = "",
                 connections: int = 4,
                 speed_limit: float = 0,
                 submissions: bool = True,
                 drafts: bool = False):
        self.classroom, self.drive, self.root = classroom, drive, Path(root)
        # my own turned-in work (GUI settings; the env vars override them, 1|0)
        self.submissions = bool(env_number("CLASSROOM_SYNC_SUBMISSIONS", submissions))
        self.drafts = bool(env_number("CLASSROOM_SYNC_DRAFTS", drafts))
        self.exports = EXPORTS[export]
        self.export_mode = export
        mode = os.environ.get("CLASSROOM_SYNC_MODE", "").strip().lower() or mode
        self.mode = MODE_ALIASES.get(mode, mode)
        self.browser_path = browser_path  # chromium mode; "" = auto-detect
        self.downloads = Path(downloads) if downloads else downloads_dir()
        self.email = email
        self.on_mode_switch = on_mode_switch or (lambda mode: None)
        self.browser: BrowserDownloader | None = None
        self.cdp = None  # cdp_browser.CDPSession, started on the first file that needs it
        self.prefetched: dict[str, tuple[Path, str] | None] = {}
        self.parallel = int(min(4, max(1, env_number("CLASSROOM_SYNC_BROWSER_PARALLEL", 1))))
        # download_engine (chromium mode): connections per file, speed cap for the whole sync (KB/s,
        # 0 = none). GUI settings; the env vars override them, like CLASSROOM_SYNC_MODE.
        self.connections = int(min(16, max(1, env_number("CLASSROOM_SYNC_CONNECTIONS", connections))))
        self.speed_limit = max(0.0, env_number("CLASSROOM_SYNC_SPEED_LIMIT", speed_limit)) * 1024  # → B/s
        self.limiter = None  # download_engine.Limiter, made with the session
        self.parts = config_dir() / "partial"  # unfinished downloads, resumed by Drive file ID
        self.browser_ok = 0
        self.browser_fail_streak = 0
        self.announcements = announcements
        self.date_prefix = date_prefix
        self.dry_run = dry_run
        self.log = log
        self.progress = progress or (lambda frac, label: None)
        self.stop_event = stop_event or threading.Event()
        # WSL writing onto a Windows drive needs Windows-safe names too.
        self.win_names = IS_WINDOWS or str(self.root.resolve()).startswith("/mnt/")
        self.manifest_path = self.root / MANIFEST_NAME
        self.manifest = {"items": {}, "files": {}}
        if self.manifest_path.exists():
            try:
                self.manifest = json.loads(self.manifest_path.read_text(encoding="utf-8"))
            except (json.JSONDecodeError, OSError):
                pass
        self.manifest.setdefault("items", {})
        self.manifest.setdefault("files", {})
        self._migrate_keys()
        self.taken: set[Path] = set()
        self.stats = {"new": 0, "updated": 0, "unchanged": 0, "failed": 0, "submitted": 0}
        self.seen_reasons: set[str] = set()

    # -- small utils -----------------------------------------------------
    def _name(self, s: str, max_len: int = 120) -> str:
        if self.win_names:
            max_len = min(max_len, 80)  # keep under Windows' 260-char path limit
        return sanitize(s, max_len, windows=self.win_names)

    def _check_stop(self) -> None:
        if self.stop_event.is_set():
            raise SyncCancelled()

    def _rel(self, p: Path) -> str:
        return p.relative_to(self.root).as_posix()

    def _abs(self, rel: str) -> Path:
        return self.root / Path(rel)

    def _unique(self, directory: Path, name: str) -> Path:
        cand = directory / name
        stem, suffix = Path(name).stem, Path(name).suffix
        n = 2
        while cand in self.taken:
            cand = directory / f"{stem} ({n}){suffix}"
            n += 1
        self.taken.add(cand)
        return cand

    def _file_name(self, title: str) -> str:
        """A real file name (my own files): sanitized as is; a long one is cut before its extension."""
        stem, ext = os.path.splitext(title)
        if not stem or not ext or len(ext) > 16:
            return self._name(title)
        return self._name(stem, (80 if self.win_names else 120) - len(ext)) + self._name(ext)

    def _migrate_keys(self) -> None:
        """Older builds keyed "files" by Drive file ID alone, so a file attached to two posts had one
        entry and was downloaded again on every sync. Re-key each entry to "<itemId>:<fileId>" of the
        post whose folder holds it; entries matching no folder are claimed later by _entry()."""
        folders = {v: k for k, v in self.manifest["items"].items()}
        files = self.manifest["files"]
        for fid in [k for k in files if ":" not in k]:
            parent = Path(files[fid].get("path", "")).parent
            iid = next((folders[p.as_posix()] for p in (parent, *parent.parents)
                        if p.as_posix() in folders), None)
            if iid:
                files.setdefault(f"{iid}:{fid}", {**files.pop(fid), "migrated": True})

    def _entry(self, table: str, key: str, fid: str):
        """Manifest entry under key ("<itemId>:<fileId>" or "<itemId>:sub:<fileId>"). An older build's
        entry under the bare file ID is moved to the first material key that asks for it."""
        t = self.manifest.setdefault(table, {})
        if key not in t and fid in t and ":sub:" not in key:
            t[key] = t.pop(fid)
            if table == "files":
                t[key]["migrated"] = True
        return t.get(key)

    def save_manifest(self) -> None:
        if self.dry_run:
            return
        self.root.mkdir(parents=True, exist_ok=True)
        tmp = self.manifest_path.with_suffix(".tmp")
        tmp.write_text(json.dumps(self.manifest, indent=1), encoding="utf-8")
        tmp.replace(self.manifest_path)

    # -- top level -------------------------------------------------------
    def run(self, courses: list[dict]) -> dict:
        if self.mode not in MODES:
            raise SetupError(f"Unknown download method “{self.mode}”. "
                             f"CLASSROOM_SYNC_MODE must be one of: {', '.join(MODES)}.")
        if not self.dry_run:
            self.root.mkdir(parents=True, exist_ok=True)
        labels = course_folder_names(courses)
        n = max(len(courses), 1)
        try:
            if self.mode in ("auto", "api"):
                try:
                    drive_precheck(self.drive)
                    self.mode = "api"
                except DriveBlocked:
                    if self.mode == "api":  # chosen explicitly: no fallback
                        raise
                    self.mode = self._fallback_mode()
                    self.on_mode_switch(self.mode)
            if self.mode == "browser":
                self.browser = BrowserDownloader(self.downloads)
                self.log(f"Browser mode: download tabs will open in your default browser"
                         f"{' (signed in as ' + self.email + ')' if self.email else ''}; "
                         f"files are picked up from {self.downloads}")
            for ci, course in enumerate(courses):
                self._check_stop()
                label = labels[course["id"]]
                self.log(f"\n=== {label} ===")
                course_dir = self.root / self._name(label)
                self._sync_course(course, course_dir,
                                  lambda f, txt, ci=ci, label=label:
                                  self.progress((ci + f) / n, f"{label} — {txt}"))
                self.save_manifest()
            self.progress(1.0, "Done")
        finally:
            if self.cdp:  # also on Stop/errors: the debugging port must not outlive the sync
                self.cdp.close()
            self.save_manifest()
        return self.stats

    def _fallback_mode(self) -> str:
        """Drive API blocked (EWU): the built-in Chromium browser if any, else the default browser."""
        import cdp_browser
        try:
            cdp_browser.find_browser(self.browser_path)
        except cdp_browser.NoBrowser:
            self.log("Your university blocks Drive for apps, and no Chromium-based browser is installed → "
                     "downloading through your default web browser instead.")
            return "browser"
        self._cdp()  # raises NotSignedIn until the user signs in via the app
        self.log("Your university blocks Drive for apps → downloading through the built-in browser instead.")
        return "chromium"

    def _cdp(self):
        if not self.cdp:
            import cdp_browser  # imports this module, so not at the top
            name, exe = cdp_browser.find_browser(self.browser_path)
            self.log(f"  Starting {name.title()} (hidden): {exe}")
            if cdp_browser.sandboxed(exe):
                self.log("  ! This is a snap/flatpak build: its sandbox may block the profile or download "
                         "folders. Prefer the distribution's regular package, or set CLASSROOM_SYNC_BROWSER_PATH.")
            self.cdp = cdp_browser.CDPSession(exe).start()  # closed in run()'s finally
            if not self.cdp.is_signed_in():
                raise cdp_browser.NotSignedIn(cdp_browser.NOT_SIGNED_IN)
            import download_engine
            self.limiter = download_engine.Limiter(self.speed_limit)
            download_engine.prune(self.parts)
        return self.cdp

    def _fetch_chromium(self, url: str, fid: str):
        """Chromium mode → (file, name) or None. A Drive file comes in resumable pieces over
        several connections (download_engine); a Docs export as one browser download.
        Raises download_engine.Refused with Google's reason."""
        import download_engine as engine
        session = self._cdp()
        try:
            if url.startswith(DRIVE_FILE_URL):
                got = engine.download(lambda u, s, e: session.fetch(u, s, e, self.stop_event), url, fid,
                                      self.parts, connections=self.connections, limiter=self.limiter,
                                      stop_event=self.stop_event, log=self.log)
                if got:
                    return got
            return session.download(url, self.stop_event)
        except engine.Refused:
            if not url.startswith(DRIVE_FILE_URL):
                raise
            # A bare Drive link may hide a Google Doc (Drive's file host refuses Docs):
            # drive.google.com/open leads a Doc to its editor, whose export we can download.
            au = f"&authuser={quote(self.email)}" if self.email else ""
            doc = session.resolve(f"https://drive.google.com/open?id={fid}{au}")
            export = browser_download_url({"id": fid, "alternateLink": doc}, self.export_mode, self.email)
            if not export or export.startswith(DRIVE_FILE_URL):
                raise
            return session.download(export, self.stop_event)

    def _sync_course(self, course: dict, course_dir: Path, progress) -> None:
        cid = course["id"]
        api = self.classroom.courses()
        sections = [
            ("Materials", api.courseWorkMaterials().list, "courseWorkMaterial"),
            ("Assignments", api.courseWork().list, "courseWork"),
        ]
        if self.announcements:
            sections.append(("Announcements", api.announcements().list, "announcements"))

        work = []
        for folder, method, key in sections:
            try:
                items = list_all(method, key, courseId=cid)
            except HttpError as e:
                self.log(f"  ! couldn't list {folder.lower()} ({e.status_code})")
                continue
            items.sort(key=lambda it: it.get("creationTime", ""))
            self.log(f"  {folder}: {len(items)}")
            work += [(course_dir / folder, it, folder) for it in items]

        subs = {}  # courseWorkId → my submission: one paged call per course
        if self.submissions and any(kind == "Assignments" for _, _, kind in work):
            try:
                for s in list_all(api.courseWork().studentSubmissions().list, "studentSubmissions",
                                  courseId=cid, courseWorkId="-", userId="me"):
                    subs[s.get("courseWorkId")] = s
            except HttpError as e:
                self.log(f"  ! couldn't list my submissions ({e.status_code})")

        if self.mode == "chromium" and self.parallel > 1 and not self.dry_run:
            self._prefetch_cdp(work)
        total = max(len(work), 1)
        for i, (parent, item, kind) in enumerate(work):
            self._check_stop()
            progress(i / total, self._title(item, kind))
            self._sync_item(parent, item, kind, subs.get(item["id"]) if kind == "Assignments" else None)

    # -- one post --------------------------------------------------------
    @staticmethod
    def _title(item: dict, kind: str) -> str:
        if kind == "Announcements":
            first = (item.get("text") or "Announcement").strip().splitlines()[0]
            return first[:60]
        return item.get("title") or "untitled"

    def _item_dir(self, parent: Path, item: dict, kind: str) -> Path:
        prev = self.manifest["items"].get(item["id"])
        if prev:
            p = self._abs(prev)
            self.taken.add(p)
            return p
        created = parse_time(item.get("creationTime")).astimezone()
        title = self._name(self._title(item, kind))
        name = f"{created:%Y-%m-%d} {title}" if self.date_prefix else title
        p = self._unique(parent, name)
        self.manifest["items"][item["id"]] = self._rel(p)
        return p

    def _sync_item(self, parent: Path, item: dict, kind: str, sub: dict | None = None) -> None:
        title = self._title(item, kind)
        item_dir = self._item_dir(parent, item, kind)
        self.log(f"  • {item_dir.name}")
        if not self.dry_run:
            item_dir.mkdir(parents=True, exist_ok=True)

        links: list[tuple[str, str]] = []
        when = parse_time(item.get("updateTime") or item.get("creationTime"))
        for m in item.get("materials", []):
            self._check_stop()
            if "driveFile" in m:
                df = m["driveFile"]["driveFile"]
                ok = (self._download_browser(df, item_dir, f"{item['id']}:{df['id']}", item.get("updateTime"), when)
                      if self.mode in ("browser", "chromium")
                      else self._download(df["id"], item_dir, df.get("title", ""), f"{item['id']}:"))
                if not ok and df.get("alternateLink"):
                    links.append((f"{df.get('title', 'Drive file')} (open online)", df["alternateLink"]))
            else:
                links += self._links(m)

        mine = self._sync_submission(item_dir, item, sub) if sub else []
        if not self.dry_run:
            self._write_info(item_dir, item, kind, title, links, mine)
            set_mtime(item_dir, parse_time(item.get("creationTime")))

    @staticmethod
    def _links(m: dict) -> list[tuple[str, str]]:
        """A non-Drive attachment as (title, url). Submissions spell it youTubeVideo, materials youtubeVideo."""
        yt = m.get("youtubeVideo") or m.get("youTubeVideo")
        if yt:
            return [(f"YouTube: {yt.get('title', '')}", yt.get("alternateLink", ""))]
        if "link" in m:
            ln = m["link"]
            return [(ln.get("title") or ln.get("url", ""), ln.get("url", ""))]
        if "form" in m:
            fm = m["form"]
            return [(f"Form: {fm.get('title', '')}", fm.get("formUrl", ""))]
        return []

    def _sync_submission(self, item_dir: Path, item: dict, sub: dict) -> list[str]:
        """My own work for one assignment → "Turned in/" (with drafts: "Turned in/_not turned in yet/").
        Returns the "## My submission" lines for _info.md."""
        state = sub.get("state", "")
        turned_in = state in SUB_STATES
        dest = item_dir / SUBMITTED_DIR / ("" if turned_in else DRAFTS_DIR)
        fetch = turned_in or self.drafts
        stamp = sub.get("updateTime")
        turned = [h["stateHistory"]["stateTimestamp"] for h in sub.get("submissionHistory", [])
                  if h.get("stateHistory", {}).get("state") == "TURNED_IN"
                  and h["stateHistory"].get("stateTimestamp")]
        when = parse_time(max(turned, key=parse_time) if turned else stamp)  # file mtimes: when I turned it in

        lines = ["", "## My submission", "", f"- State: {SUB_STATES.get(state, 'Not turned in')}"]
        if turned_in and turned:
            lines.append(f"- Turned in: {when.astimezone():%Y-%m-%d %H:%M}")
        if sub.get("late"):
            lines.append("- Late")
        if sub.get("assignedGrade") is not None:
            out_of = f" / {item['maxPoints']:g}" if item.get("maxPoints") else ""
            lines.append(f"- Grade: {sub['assignedGrade']:g}{out_of}")
        if sub.get("alternateLink"):
            lines.append(f"- Open my submission: {sub['alternateLink']}")
        for kind in ("shortAnswerSubmission", "multipleChoiceSubmission"):
            if sub.get(kind, {}).get("answer"):
                lines.append(f"- My answer: {sub[kind]['answer']}")

        if fetch and not self.dry_run and dest.is_dir():
            self.taken.update(dest.iterdir())  # an earlier submission's files are kept, never overwritten
        files = []
        for a in sub.get("assignmentSubmission", {}).get("attachments", []):
            self._check_stop()
            if "driveFile" not in a:
                files += [f"[{t}]({u})" for t, u in self._links(a)]
                continue
            df = a["driveFile"]
            prefix = f"{item['id']}:sub:"
            ok = fetch and (
                self._download_browser(df, dest, prefix + df["id"], stamp, when, mine=True)
                if self.mode in ("browser", "chromium")
                else self._download(df["id"], dest, df.get("title", ""), prefix, stamp, when, mine=True))
            got = self.manifest["files"].get(prefix + df["id"]) if ok else None
            if got:
                files.append(self._abs(got["path"]).relative_to(item_dir).as_posix())
            elif ok or not df.get("alternateLink"):
                files.append(df.get("title") or df["id"])
            else:
                files.append(f"[{df.get('title') or 'Drive file'} (open online)]({df['alternateLink']})")
        if files:
            lines += ["- Files in this submission:"] + [f"  - {f}" for f in files]
        return lines

    def _write_info(self, item_dir: Path, item: dict, kind: str, title: str, links, mine=()) -> None:
        created = parse_time(item.get("creationTime")).astimezone()
        lines = [f"# {title}", "", f"- Posted: {created:%Y-%m-%d %H:%M}"]
        due = item.get("dueDate")
        if due:
            t = item.get("dueTime", {})
            d = datetime(due["year"], due["month"], due["day"],
                         t.get("hours", 0), t.get("minutes", 0), tzinfo=timezone.utc)
            lines.append(f"- Due: {d.astimezone():%Y-%m-%d %H:%M}")
        if item.get("maxPoints"):
            lines.append(f"- Points: {item['maxPoints']}")
        if item.get("alternateLink"):
            lines.append(f"- Open in Classroom: {item['alternateLink']}")
        body = item.get("description") or (item.get("text") if kind == "Announcements" else "")
        if body:
            lines += ["", "## Description", "", body.strip()]
        if links:
            lines += ["", "## Links", ""] + [f"- [{t}]({u})" for t, u in links]
        lines += mine
        content = "\n".join(lines) + "\n"
        info = item_dir / "_info.md"
        if not info.exists() or info.read_text(encoding="utf-8") != content:
            info.write_text(content, encoding="utf-8")
        set_mtime(info, created)

    # -- Drive -----------------------------------------------------------
    def _download(self, file_id: str, dest_dir: Path, title: str = "", prefix: str = "",
                  stamp: str | None = None, when: datetime | None = None, mine: bool = False) -> bool:
        """API mode. Manifest key = prefix + file ID. My own files (mine): stamp = the submission's
        updateTime (kept unless it and the file both changed), when = the mtime (turn-in time)."""
        try:
            meta = self.drive.files().get(
                fileId=file_id, supportsAllDrives=True,
                fields="id,name,mimeType,modifiedTime,shortcutDetails").execute()
        except HttpError as e:
            reason, _ = http_error_info(e)
            self.log(f"    ! {title or 'Drive file'}: {e.status_code} {reason}")
            if reason not in self.seen_reasons:  # explain each new kind of error once
                self.seen_reasons.add(reason)
                self.log("      → " + explain_drive_error(e).replace("\n\n", "\n      → "))
            self.stats["failed"] += 1
            return False

        mime = meta["mimeType"]
        if mime == SHORTCUT_MIME:
            target = meta.get("shortcutDetails", {}).get("targetId")
            return self._download(target, dest_dir, "", prefix, stamp, when, mine) if target else False
        if mime == FOLDER_MIME:
            return self._download_folder(meta, dest_dir, prefix, stamp, when, mine)

        name = self._file_name(meta["name"]) if mine else self._name(meta["name"])
        if mime in self.exports:
            export_mime, ext = self.exports[mime]
            if not name.lower().endswith(ext):
                name += ext
            request = self.drive.files().export_media(fileId=file_id, mimeType=export_mime)
        elif mime.startswith("application/vnd.google-apps."):
            return False  # Forms, Sites, ... → link in _info.md
        else:
            request = self.drive.files().get_media(fileId=file_id, supportsAllDrives=True)

        key = prefix + file_id
        prev = self._entry("files", key, file_id)
        if prev and self._abs(prev["path"]).exists():
            self.taken.add(self._abs(prev["path"]))
        # my own file moves on to another folder ("_not turned in yet" → "Turned in"): a new copy there
        if prev and self._abs(prev["path"]).exists() and (not mine or self._abs(prev["path"]).parent == dest_dir):
            dest = self._abs(prev["path"])
            if prev.get("modifiedTime") == meta["modifiedTime"] or (mine and prev.get("itemUpdateTime") == stamp):
                self.stats["unchanged"] += 1
                return True
            action = "updated"
        else:
            dest = self._unique(dest_dir, name)
            action = "new"

        self.log(f"    ↑ my file: {dest.name}" if mine else f"    ↓ {dest.name}")
        if self.dry_run:
            return True
        part = dest.with_name(dest.name + ".part")
        try:
            dest.parent.mkdir(parents=True, exist_ok=True)
            with io.FileIO(str(part), "wb") as fh:
                dl = MediaIoBaseDownload(fh, request, chunksize=8 * 1024 * 1024)
                done = False
                while not done:
                    self._check_stop()
                    _, done = dl.next_chunk(num_retries=3)
            part.replace(dest)
        except SyncCancelled:
            part.unlink(missing_ok=True)
            raise
        except (HttpError, OSError) as e:
            part.unlink(missing_ok=True)
            code = getattr(e, "status_code", None)
            reason = "download disabled by the teacher" if code == 403 else str(code or e)
            self.log(f"    ! {meta['name']}: {reason}")
            self.stats["failed"] += 1
            return False

        set_mtime(dest, when or parse_time(meta["modifiedTime"]))
        self.manifest["files"][key] = {"path": self._rel(dest), "modifiedTime": meta["modifiedTime"],
                                       **({"itemUpdateTime": stamp} if mine else {})}
        self.stats[action] += 1
        self.stats["submitted"] += mine
        return True

    def _browser_skip(self, key: str, fid: str, stamp: str | None, mine: bool = False) -> str | None:
        """'unchanged' / 'failed' when a browser-mode file must not be fetched again.
        stamp: the post's (or my submission's) updateTime."""
        prev = self._entry("files", key, fid)
        if prev and self._abs(prev["path"]).exists() and prev.pop("migrated", False) and "itemUpdateTime" in prev:
            prev["itemUpdateTime"] = stamp  # an older build may hold the other post's time: no refetch for that
        if prev and self._abs(prev["path"]).exists() and (
                prev.get("itemUpdateTime") == stamp or "modifiedTime" in prev):
            return "unchanged"
        failed_before = self._entry("failed", key, fid)
        failed_at = self._entry("failed_at", key, fid) or 0  # missing: an older build's, retried
        # my own files: a 404 / no access won't clear by itself, so only a changed submission retries
        if (failed_before is not None and failed_before == stamp
                and (mine or time.time() - failed_at < RETRY_FAILED_AFTER)):
            return "failed"
        return None

    def _prefetch_cdp(self, work) -> None:
        """CLASSROOM_SYNC_BROWSER_PARALLEL > 1: download a course's new files concurrently
        (one tab each in the same session); _download_browser then files them in order."""
        from concurrent.futures import ThreadPoolExecutor
        jobs = {}  # manifest key → (url, file ID); a file in two posts is fetched once here (same part file)
        for _, item, _ in work:
            for m in item.get("materials", []):
                df = m.get("driveFile", {}).get("driveFile")
                url = df and browser_download_url(df, self.export_mode, self.email)
                key = df and f"{item['id']}:{df['id']}"
                if (url and all(df["id"] != f for _, f in jobs.values())
                        and not self._browser_skip(key, df["id"], item.get("updateTime"))):
                    jobs[key] = (url, df["id"])
        if not jobs:
            return
        self._cdp()  # started once, before the threads share it
        self.log(f"  Downloading {len(jobs)} file(s), {self.parallel} at a time…")
        pool = ThreadPoolExecutor(self.parallel)
        try:
            futures = {key: pool.submit(self._fetch_chromium, url, fid) for key, (url, fid) in jobs.items()}
            for key, fut in futures.items():
                try:
                    self.prefetched[key] = fut.result()
                except (SyncCancelled, SetupError):
                    raise
                except Exception as e:  # reported when the file's turn comes
                    self.prefetched[key] = e
        finally:
            pool.shutdown(cancel_futures=True)

    def _download_browser(self, df: dict, item_dir: Path, key: str, stamp: str | None, when: datetime,
                          mine: bool = False) -> bool:
        """Browser and chromium modes: fetch through a browser. A teacher's file is named after the
        Classroom title; mine keep their real name. stamp: the post's (or my submission's) updateTime,
        when: the file's mtime. key: the manifest key."""
        url = browser_download_url(df, self.export_mode, self.email)
        if not url:
            return False
        fid, title = df["id"], df.get("title") or df["id"]
        prev = self._entry("files", key, fid)
        if prev and self._abs(prev["path"]).exists():
            self.taken.add(self._abs(prev["path"]))
        skip = self._browser_skip(key, fid, stamp, mine)
        if skip == "unchanged":
            self.stats["unchanged"] += 1
            return True
        if skip == "failed":
            self.log(f"    – {title}: skipped (didn't download last time; tried again "
                     + ("when you change your submission)" if mine
                        else "a day later, or sooner if the post changes)"))
            self.stats["failed"] += 1
            return False
        self.log(f"    ↑ my file: {title}" if mine else f"    ↓ {title}  ({self.mode})")
        if self.dry_run:
            return True

        why, resume = "", False
        if self.mode == "chromium":
            import download_engine as engine
            try:
                got = self.prefetched.pop(key) if key in self.prefetched else self._fetch_chromium(url, fid)
                if isinstance(got, Exception):
                    raise got
            except (SyncCancelled, SetupError):
                raise
            except engine.Refused as e:  # Google said no: its reason
                got, why = None, f"Google refused: {e}"
            except Exception as e:  # network trouble: finished pieces are kept for the next sync
                got, why, resume = None, f"{str(e) or type(e).__name__} (continues next sync)", True
            f, fname = got or (None, "")
        else:
            f = self.browser.fetch(url, self.stop_event)
            fname = f.name if f else ""
        if not f:
            self.stats["failed"] += 1
            if not resume:
                self.manifest.setdefault("failed", {})[key] = stamp
                self.manifest.setdefault("failed_at", {})[key] = int(time.time())
            if why:  # an answer, just not the file: says nothing about the browser setup
                self.log(f"    ! {title}: {why}")
                return False
            self.browser_fail_streak += 1
            self.log(f"    ! {title}: no download arrived (teacher disabled downloads, no access, "
                     f"or the browser isn't signed in)")
            if self.browser_ok == 0 and self.browser_fail_streak >= 3:
                as_email = f" as {self.email}" if self.email else ""
                if self.mode == "chromium":
                    raise SetupError(
                        "Nothing downloaded through the built-in browser for 3 files in a row.\n\n"
                        f"Click “Sign in to Google for downloads…”, sign in{as_email}, "
                        "close that window, then Sync again.")
                raise SetupError(
                    "Nothing arrived through your browser for 3 files in a row.\n\n"
                    f"1. Open classroom.google.com in your default browser and make sure you're signed in"
                    f"{as_email}.\n"
                    "2. Turn OFF “Ask where to save each file” in the browser's download settings.\n"
                    f"3. The app watches this folder: {self.downloads}\n"
                    "    If your browser saves somewhere else, set it under Options → Browser downloads folder.")
            return False
        self.browser_ok += 1
        self.browser_fail_streak = 0
        self.manifest.setdefault("failed", {}).pop(key, None)
        self.manifest.get("failed_at", {}).pop(key, None)

        if not df.get("title") and fname:  # Classroom gave only the ID: use the file's own name
            title = fname
        name = self._file_name(title) if mine else self._name(title)
        ext, have = Path(fname).suffix, Path(name).suffix
        # Google Docs titles have no extension. My own files' titles are real file names ("main.cpp"):
        # an extension is added only if there is none, or to a Docs export.
        if have.lower() != ext.lower() and (not mine or not have or not url.startswith(DRIVE_FILE_URL)):
            name += ext
        if prev and self._abs(prev["path"]).exists() and (not mine or self._abs(prev["path"]).parent == item_dir):
            dest, action = self._abs(prev["path"]), "updated"
            dest.unlink()
        else:  # (mine: a draft that is now turned in gets a new copy in "Turned in")
            dest, action = self._unique(item_dir, name), "new"
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.move(str(f), str(dest))
        set_mtime(dest, when)
        self.manifest["files"][key] = {"path": self._rel(dest), "itemUpdateTime": stamp}
        self.stats[action] += 1
        self.stats["submitted"] += mine
        return True

    def _download_folder(self, meta: dict, dest_dir: Path, prefix: str = "", stamp=None, when=None,
                         mine=False) -> bool:
        folder = self._unique(dest_dir, self._name(meta["name"]))
        children = list_all(self.drive.files().list, "files",
                            q=f"'{meta['id']}' in parents and trashed = false",
                            fields="nextPageToken, files(id)",
                            supportsAllDrives=True, includeItemsFromAllDrives=True)
        ok = True
        for child in children:
            ok &= self._download(child["id"], folder, "", prefix, stamp, when, mine)
        return ok


# ───────────────────────── CLI ─────────────────────────

def main() -> None:
    import argparse
    p = argparse.ArgumentParser(description="Download Google Classroom for offline use.")
    p.add_argument("-o", "--output", type=Path, default=None)
    p.add_argument("-c", "--course", action="append", help="course name contains (repeatable)")
    p.add_argument("--export", choices=["office", "pdf"], default="office")
    p.add_argument("--announcements", action="store_true")
    p.add_argument("--include-archived", action="store_true")
    p.add_argument("--no-date-prefix", action="store_true")
    p.add_argument("--dry-run", action="store_true")
    a = p.parse_args()

    try:
        classroom, drive = build_services(get_credentials())
    except SetupError as e:
        sys.exit(str(e))
    courses = list_courses(classroom, a.include_archived)
    if a.course:
        w = [x.lower() for x in a.course]
        courses = [c for c in courses if any(x in c["name"].lower() for x in w)]
    s = Syncer(classroom, drive, a.output or default_output_dir(), export=a.export,
               announcements=a.announcements, date_prefix=not a.no_date_prefix, dry_run=a.dry_run)
    print(s.run(courses))


if __name__ == "__main__":
    main()
