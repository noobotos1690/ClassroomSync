"""
download_engine — segmented, resumable downloads with limits (built-in browser mode).

One file is cut into pieces that several connections fetch at once: a free connection
takes the next missing piece, so all of them stay busy until the end. Finished pieces
are recorded in a resume state beside the part file, so a Stop, a crash or a dropped
network continues where it left off on the next sync. A token bucket caps the speed of
the whole sync, and a failed request is retried at once, then after 1, 2, 4… seconds.

The ideas follow Mister Download Manager's engine (github.com/anefzaoui/misterdownloadmanager,
crates/engine: planner, limiter, state, sites/gdrive). No code was copied: it is GPL-3.0.

The transport is a callable, so this module never sees cookies: built-in browser mode
passes cdp_browser.CDPSession.fetch, which runs each request as fetch() inside our own
browser profile. fetch(url, start, end) returns a dict:
    status        HTTP status (0: no answer, e.g. a network error)
    url           the address after redirects
    range         Content-Range ("bytes 0-99/1234")
    etag, modified  ETag / Last-Modified: a resumed file must still be the same version
    disposition   Content-Disposition (the server's file name)
    data          the bytes of a 206 answer
    next          an HTML page's way on to the file (Drive's "can't scan for viruses" form)
    error         an HTML page's error text (Drive's "too many users downloaded it" page)
No GUI and no browser code here.
"""

from __future__ import annotations

import json
import os
import re
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import unquote, urlparse

import classroom_core as core

PIECE = 2 << 20  # bytes per request
CONNECTIONS = 4  # per file (CLASSROOM_SYNC_CONNECTIONS)
MAX_CONNECTIONS = 16
BACKOFF = (0, 1, 2, 4, 8, 16)  # seconds before each retry of one request
MAX_HOPS = 3  # Drive pages followed on the way to a file
REFUSED = (401, 403, 404, 410)  # the server won't give this file: retrying doesn't help
KEEP_DAYS = 30  # unfinished downloads untouched this long are deleted
STATE_VERSION = 1


class Refused(Exception):
    """The server said no (no access, no such file, an error page): retrying now won't help."""


class Limiter:
    """Token bucket shared by every connection of a sync. rate in bytes/s; 0 = unlimited.
    Up to one second's budget builds up while nothing is fetched."""

    def __init__(self, rate: float = 0):
        self.rate, self.tokens, self.last = rate, 0.0, time.monotonic()
        self.lock = threading.Lock()

    def take(self, n: int, stop_event: threading.Event | None = None) -> None:
        if self.rate <= 0:
            return
        with self.lock:
            now = time.monotonic()
            self.tokens = min(self.rate, self.tokens + (now - self.last) * self.rate) - n
            self.last = now
            wait = -self.tokens / self.rate
        _sleep(wait, stop_event)


def _sleep(seconds: float, stop_event: threading.Event | None) -> None:
    end = time.monotonic() + seconds
    while (left := end - time.monotonic()) > 0:
        if stop_event is None:
            time.sleep(left)
        elif stop_event.wait(min(left, 0.5)):
            break
    if stop_event is not None and stop_event.is_set():
        raise core.SyncCancelled()


def _retry(call, stop_event):
    """call() until it returns: errors and bad answers are retried after each BACKOFF pause."""
    for wait in (*BACKOFF, None):
        try:
            return call()
        except (core.SyncCancelled, Refused):
            raise
        except Exception:
            if wait is None:
                raise
        _sleep(wait, stop_event)


def _range(a: dict) -> tuple[int, int, int] | None:
    m = re.fullmatch(r"bytes (\d+)-(\d+)/(\d+)", (a.get("range") or "").strip())
    return tuple(map(int, m.groups())) if m else None


def _version(a: dict) -> list[str]:
    return [a.get("etag") or "", a.get("modified") or ""]


def _filename(disposition: str) -> str:
    m = re.search(r"filename\*\s*=\s*[\w-]+'[^']*'([^;]+)", disposition or "", re.I)
    if m:
        return unquote(m.group(1).strip())
    m = re.search(r'filename\s*=\s*"([^"]*)"|filename\s*=\s*([^;]+)', disposition or "", re.I)
    return (m.group(1) or m.group(2)).strip() if m else ""


def same_site(nxt: str, url: str) -> bool:
    """Only follow a page to the same host or to Google's own (never a form off Drive)."""
    a, b = urlparse(nxt), urlparse(url)
    return a.scheme in ("http", "https") and bool(a.hostname) and (
        a.hostname == b.hostname or a.hostname.endswith((".google.com", ".googleusercontent.com")))


def _mb(n: float) -> str:
    return f"{n / 1048576:.1f} MB"


def _probe(fetch, url: str, piece: int, stop_event) -> dict | None:
    """The first piece, after following Drive's pages. None: the server doesn't take ranges."""
    for _ in range(MAX_HOPS + 1):
        a = _retry(lambda: fetch(url, 0, piece - 1), stop_event)
        if a.get("next") and same_site(a["next"], url):
            url = a["next"]
            continue
        if a.get("error"):
            raise Refused(a["error"])
        if a.get("status") in REFUSED:
            raise Refused(f"HTTP {a['status']}")
        rng = _range(a)
        if a.get("status") != 206 or not rng or rng[0] != 0 or a.get("data") is None:
            return None
        a["url"], a["total"] = a.get("url") or url, rng[2]
        return a
    return None


def download(fetch, url: str, key: str, part_dir: Path, *, connections: int = CONNECTIONS,
             limiter: Limiter | None = None, stop_event: threading.Event | None = None,
             log=print, piece: int = PIECE) -> tuple[Path, str] | None:
    """Fetch url in pieces into part_dir/<key>.part → (finished file, the server's file name).
    None when the server doesn't take ranges (download it another way). Raises Refused,
    SyncCancelled, or the last error; finished pieces are kept for the next try."""
    stop_event = stop_event or threading.Event()
    limiter = limiter or Limiter()
    if limiter.rate > 0:  # about a second of budget per request
        piece = int(max(64 << 10, min(piece, limiter.rate)))
    first = _probe(fetch, url, piece, stop_event)
    if first is None:
        return None
    url, total, version = first["url"], first["total"], _version(first)
    part_dir.mkdir(parents=True, exist_ok=True)
    part, state_file = part_dir / f"{key}.part", part_dir / f"{key}.json"

    state = {}
    try:
        state = json.loads(state_file.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        pass
    same = (state.get("version") == STATE_VERSION and state.get("total") == total
            and state.get("validators") == version and state.get("piece", 0) > 0
            and part.exists() and part.stat().st_size == total)
    if same:
        piece, done = state["piece"], set(state.get("done", []))
    else:
        done = set()
        with open(part, "wb") as f:
            f.truncate(total)
    state = {"version": STATE_VERSION, "url": url, "total": total, "validators": version,
             "piece": piece, "done": []}
    count = -(-total // piece)
    if done:
        log(f"    resuming at {100 * min(len(done) * piece, total) // total}% "
            f"({_mb(min(len(done) * piece, total))} of {_mb(total)})")

    lock = threading.Lock()

    def save(f, i: int) -> None:  # bytes on disk first, so the state never claims what isn't there
        f.flush()
        os.fsync(f.fileno())
        with lock:
            done.add(i)
            state["done"] = sorted(done)
            tmp = state_file.with_suffix(".tmp")
            tmp.write_text(json.dumps(state), encoding="utf-8")
            tmp.replace(state_file)

    with open(part, "r+b") as f:
        if 0 not in done and len(first["data"]) >= min(piece, total):
            f.write(first["data"][:min(piece, total)])
            save(f, 0)
    todo = [i for i in range(count) if i not in done]
    failed = threading.Event()  # the first error stops the other connections

    def get(i: int) -> bytes:
        start = i * piece
        end = min(total, start + piece) - 1
        limiter.take(end - start + 1, stop_event)
        a = fetch(url, start, end)
        if a.get("status") in REFUSED:
            raise Refused(f"HTTP {a['status']}")
        if (a.get("status") != 206 or _range(a) != (start, end, total)
                or len(a.get("data") or b"") != end - start + 1 or _version(a) != version):
            raise OSError(f"unexpected answer for bytes {start}-{end}: HTTP {a.get('status')} "
                          f"{a.get('message', '')}".strip())
        return a["data"]

    def worker() -> None:
        with open(part, "r+b") as f:
            while not failed.is_set():
                with lock:
                    if not todo:
                        return
                    i = todo.pop(0)
                try:
                    if stop_event.is_set():
                        raise core.SyncCancelled()
                    data = _retry(lambda: get(i), stop_event)
                except BaseException:
                    failed.set()
                    raise
                f.seek(i * piece)
                f.write(data)
                save(f, i)

    began, k = time.monotonic(), max(1, min(connections, MAX_CONNECTIONS, len(todo)))
    if todo:
        with ThreadPoolExecutor(k) as pool:
            futures = [pool.submit(worker) for _ in range(k)]
        for fut in futures:
            fut.result()  # re-raises the first worker's error
    state_file.unlink(missing_ok=True)
    took = time.monotonic() - began
    if total >= 8 << 20 and took > 0:
        log(f"    ✓ {_mb(total)} in {took:.0f} s ({_mb(total / took)}/s, {k} connection(s))")
    return part, _filename(first.get("disposition", ""))


def prune(part_dir: Path, days: float = KEEP_DAYS) -> None:
    """Delete unfinished downloads nobody resumed for `days` (their posts may be gone)."""
    cutoff = time.time() - days * 86400
    for p in part_dir.glob("*"):
        try:
            if p.stat().st_mtime < cutoff:
                p.unlink()
        except OSError:
            pass
