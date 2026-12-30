# PARITY.md — Python → Rust port checklist

Phase 0 audit (2026-12-05) of the Python app. **The code is the truth** where it differs from CLAUDE.md.
Every item below must end up `[x]` (ported, tested) or carry a note saying why it changed or was dropped.

Legend: `[ ]` to port · `[x]` ported + tested · `[~]` changed on purpose (reason given) · `[-]` dropped (reason given) ·
**NEW** = not in the Python app, added by the Rust brief.

Python files audited: `classroom_core.py` (1113 lines), `cdp_browser.py` (498), `download_engine.py` (253),
`app.py` (672), `tests/test_sync.py` (778), `tests/test_cdp_browser.py` (492), `tests/test_download_engine.py` (170),
`build.bat`, `ClassroomSync.spec`, `requirements.txt`, `.env.example`, `README.md`, `CLAUDE.md`.
Also inspected read-only on the real machine: `%APPDATA%\ClassroomSync\` and `O:\Desktop\Classroom\` (manifest + files).

---

## Phase status

| Phase | State |
|---|---|
| 0 Audit | done (f7e7064) |
| 1 Core + CLI | done: `crates/core` (auth, REST client, manifest, naming, download engine, Syncer) + `cli/`. 44 Rust tests. Real-account `--dry-run` (chromium): 109 unchanged, 1 new (the MKT post sharing a file, bug a), manifest byte-identical. |
| 2 CDP | done: `crates/cdp` (discovery, hidden session, Job Object). 64 Rust tests + opt-in real-Brave test. Real sync of MKT 7101 into a scratch folder: 12 files in 63 s, all byte-identical to the Python copies; 10/11 `_info.md` byte-identical (the 11th only gains the newer "My submission" section). |
| 3 GUI | done: `app/` (Slint 1.19, software renderer, `windows_subsystem`). Seen on this machine: setup wizard, main screen with the real account (31 courses), System/Light/Dark incl. title bar. Idle: 41 MB working set, 11 MB private. Clicked flows (Sync, Stop, sign-in window, dialogs) are written but were not driven by hand; no real-folder sync from the GUI yet. Optional tray icon skipped. |
| 4 Packaging | done: icon + version resource, opt-in bundled `credentials.json`, `build.bat` (CRLF), **installer** `dist\ClassroomSync-Setup.exe`, 8.0 MB (Inno Setup `setup.exe`: Start menu entry + uninstaller; per-user, no admin; uninstall keeps `%APPDATA%\ClassroomSync` and the Classroom folder; added 2026-12-06). |
| 5 Tests + numbers | golden Python-vs-Rust run, §5 measurements. |

Phase 1 bug fixes (§3) with tests in `crates/core/tests/sync.rs`: a (migration, ported), b, c, d1, d2, d9, d10.
d3 (atomic replace, cross-drive safe) is exercised by the changed-post tests.
Phase 2: d7 fixed (Job Object, verified by a hard kill).
d4 is fixed for the token and manifest (tmp + rename); settings come in Phase 3.

---

## 0. Decisions (D1, D2 accepted 2026-12-05 with "start Phase 1")

| # | Question | Recommendation |
|---|---|---|
| D1 | Default-browser mode (`browser`) | **Drop it.** It's only used when no Chromium browser exists. Brave is installed, and `settings.json` already says `chromium`. Map `browser` → `chromium` on load (like `edge`). With no Chromium browser, show the existing `NoBrowser` install hints. That removes ~150 Python lines plus the Downloads-folder watcher and the "Browser downloads folder…" button. |
| D2 | `.env` location (**NEW**, Python reads real env vars only) | `%APPDATA%\ClassroomSync\.env`, then `.env` next to the exe. Precedence: real env > `.env` > settings > default. |
| D3 | Theme (**NEW**, requested): Light / Dark / System | New setting `theme` = `"system"` (default) \| `"light"` \| `"dark"`; spec in §1.21. |
| D4 | Git | Done: `git init` + a baseline commit of the Python app, so "commit after each phase" works. |
| D5 | Bug 3c (files without extension) | **Not reproduced on disk** (§3c). Need to know where you saw the names without an extension. |

---

## 1. Feature inventory

### 1.1 Auth
- [x] Installed-app OAuth (Desktop client from `credentials.json` key `"installed"`), loopback on `127.0.0.1:<random port>`, system browser, `prompt=consent`, **5-minute timeout**, success page text "Signed in! You can close this tab and go back to Classroom Sync." (`classroom_core.py:234-240`). Rust: hand-written + PKCE (Python's oauthlib flow has no PKCE: `[~]` adds it).
- [x] SCOPES exactly as `classroom_core.py:45-54` (7 scopes incl. `openid`, `userinfo.email`). **Never fail on scope mismatch**: Google returns `classroom.coursework.me.readonly` as `classroom.student-submissions.me.readonly` (§6.2; Python sets `OAUTHLIB_RELAX_TOKEN_SCOPE`, line 40).
- [x] Credentials file lookup: `%APPDATA%\ClassroomSync\credentials.json` first, then one bundled in the exe (`client_secrets_path`, line 141). Rust: bundle via `include_bytes!` only if `credentials.json` sits next to `build.bat` at build time (same rule as Python). **P1:** `%APPDATA%` lookup done; **P4:** bundled copy via `build.bat` → `CLASSROOM_SYNC_BUNDLE` → `include_bytes!`, written to `%APPDATA%` at start if none is there (compile-checked with a dummy file).
- [~] Token: load `token-v2.json`, refresh if expired, refresh failure → interactive sign-in (or `SetupError("Not signed in.")` when non-interactive). Saved after every connect, `chmod 600` (lines 212-255). **P1:** kept in Windows Credential Manager (`google-oauth.ClassroomSync`), fallback file `token-rs.json`; `token-v2.json` imported once and never rewritten. Tested.
- [x] Sign out = delete the token (line 258) + GUI offers to delete all browser profiles (`app.py:495-508`). **P1:** token deletion done (all three copies). **P3:** the profile-deletion offer ported (`App::sign_out`).
- [x] Account e-mail: OpenID `https://openidconnect.googleapis.com/v1/userinfo` first (works when Drive is blocked), Drive `about.get(fields=user(emailAddress))` as fallback, else `""` (lines 268-279).
- [~] Token storage: keyring (Windows Credential Manager) with file fallback. On first run, **import** `refresh_token` from `token-v2.json` and **leave that file in place** (rollback to Python keeps working).

### 1.2 Course listing
- [x] `courses.list(studentId=me, courseStates=[ACTIVE] (+ARCHIVED if include_archived), pageSize=100)`, all pages, sorted by `name.lower()` (lines 304-307).
- [x] Folder name = course name; ` - <section>` appended **only** when two courses share a name and the course has a section (lines 310-319). **P1:** plus bug d10 fix.
- [x] GUI list text: `name  ·  section` + `  (archived)` for `courseState == ARCHIVED` (`app.py:415-417`).
- [x] Selection stored as **excluded** IDs, so new courses are ticked by default (`app.py:398`, `412`).

### 1.3 Posts, layout, dates
- [x] Per course: `courseWorkMaterials.list` → `Materials`, `courseWork.list` → `Assignments`, `announcements.list` → `Announcements` (only with the option). All pages, `pageSize=100` (lines 672-691).
- [x] Per section: an `HttpError` logs `  ! couldn't list <materials|assignments|announcements> (<code>)` and goes on (line 687). Logs `  <Folder>: <n>` (line 690).
- [x] Items sorted by `creationTime` string within each section, then processed in order: Materials, Assignments, Announcements (line 689). Note: sorting needs the whole course's list, so "stream" = per course, never across courses.
- [x] Item folder `YYYY-MM-DD <sanitized title>` (local date of `creationTime`), or just the title with `date_prefix` off (lines 718-729).
- [x] Item folders **reused by item ID** from the manifest (rename or prefix toggle → no duplicates) (line 719).
- [x] Duplicate target names within one run → ` (2)`, ` (3)` … before the extension (`_unique`, lines 529-537).
- [x] Announcement title = first line of `text`, max 60 chars, "Announcement" if empty (line 714; see bug 3d-1). **P1:** bug d1 fixed.
- [x] Item folder mtime = `creationTime` (line 755); `_info.md` mtime = `creationTime` (line 846).
- [x] Progress = `(course_index + item_index/items) / courses`, label `"<course> — <item title>"`; `1.0, "Done"` at the end (lines 606-610, 707).
- [x] Manifest saved after every course and in `finally` (lines 609, 614).
- [x] `=== <course> ===` and `  • <item folder name>` log lines (lines 604, 734).

### 1.4 `_info.md` (byte-exact, UTF-8, **CRLF on Windows** (Python `write_text`; found in Phase 2), compared with universal newlines; rewritten only if the content changed, lines 823-846)
```
# <title>

- Posted: YYYY-MM-DD HH:MM            (local time)
- Due: YYYY-MM-DD HH:MM               (dueDate+dueTime are UTC → local; only if dueDate)
- Points: <maxPoints as JSON gave it> (only if maxPoints truthy)
- Open in Classroom: <alternateLink>  (only if present)

## Description                         (description; announcements: text)

<body stripped>

## Links

- [<title>](<url>)                     (one per link)
<"## My submission" block, §1.5>
```
- [x] Link titles: `YouTube: <title>`, `<link title or url>`, `Form: <title>`, `<Drive title> (open online)` (lines 747-769).
- [x] Number formatting: `Points` prints Python `str(maxPoints)` (`10`, or `10.5`); the grade uses `:g` (`9.5 / 10`). The Rust port must match these exactly (golden test).

### 1.5 My turned-in work (§5.8, added 2026-12-05)
- [x] One `courseWork.studentSubmissions.list(courseId, courseWorkId="-", userId="me")` per course, all pages, only if the course has assignments and the option is on. Matched by `courseWorkId`. Error → `  ! couldn't list my submissions (<code>)` (lines 693-700).
- [x] TURNED_IN / RETURNED → `<assignment>\Turned in\`; others → only with drafts, into `Turned in\_not turned in yet\` (lines 774-777).
- [x] `stamp` = submission `updateTime`; `when` (mtime) = latest TURNED_IN `stateTimestamp` in `submissionHistory`, else `updateTime` (lines 778-782).
- [x] Real file names (`_file_name`: sanitize, cut a long name **before** the extension, lines 539-544); extension added only when the title has none or for a Docs export (line 1057).
- [x] Everything already in the destination folder is registered as taken → old copies never overwritten (`main (2).cpp`) (line 799).
- [x] `## My submission` lines (lines 784-820): State, Turned in (local, only while turned in), Late, `Grade: g / maxPoints:g`, Open my submission, My answer (short answer / multiple choice), "Files in this submission:" with paths relative to the assignment folder, titles, or `[title (open online)](link)`.
- [x] Submission attachments: `driveFile` is **not** double-wrapped; video key `youTubeVideo` (materials: `youtubeVideo`) (line 760).
- [x] Logs `    ↑ my file: <name>`; stats `submitted`.

### 1.6 API download mode (`_download`, lines 849-928)
- [x] `files.get(fileId, supportsAllDrives, fields=id,name,mimeType,modifiedTime,shortcutDetails)`.
- [x] Shortcut → follow `targetId`; folder → recurse with `files.list(q="'<id>' in parents and trashed = false", fields=nextPageToken, files(id), supportsAllDrives, includeItemsFromAllDrives)` into a sub-folder (lines 867-871, 1072-1082).
- [x] Google-native export per `EXPORTS` (office: docx/xlsx/pptx, drawing → pdf; pdf: everything → pdf); ext appended if missing; other `google-apps.*` → link (lines 62-78, 874-880).
- [x] Binary via `alt=media`, streamed to `<name>.part`, then renamed; Stop checked per chunk (lines 902-911).
- [x] Unchanged if `modifiedTime` equal (or, for my files, submission `updateTime` equal) (line 891).
- [x] Errors: `    ! <title>: <code> <reason>`, plus `      → <explanation>` once per new reason; download error 403 → `download disabled by the teacher` (lines 857-864, 915-921).
- [x] mtime = `when` or Drive `modifiedTime`. Manifest `{path, modifiedTime[, itemUpdateTime]}`.

### 1.7 Built-in browser mode `chromium` (CDP, `cdp_browser.py`)
- [x] Discovery order (lines 184-195): `CLASSROOM_SYNC_BROWSER_PATH`, `browser_path` setting (each only if the file exists; Firefox family refused with the exact message at line 179), then Windows `App Paths` HKCU→HKLM for msedge/chrome/brave/chromium/vivaldi, then `<ProgramFiles|ProgramFiles(x86)|LOCALAPPDATA>\<vendor>\Application\<exe>`; Linux `which` list with non-sandboxed first; macOS `/Applications`. Every candidate must exist. `NoBrowser` with per-OS hints (lines 45-56). **P2:** fake-OS tests (Windows registry/dirs, Linux snap ordering, macOS, explicit paths, Firefox refused).
- [x] `browser_name()` (edge/chrome/brave/chromium/vivaldi/exe stem), `sandboxed()` (snap/flatpak, `#!` wrappers).
- [x] Profile per browser: `%APPDATA%\ClassroomSync\browser-profile\<name>` (line 201).
- [x] Sign-in window: plain launch `--user-data-dir=<profile> --no-first-run --no-default-browser-check https://accounts.google.com/ServiceLogin?continue=https://classroom.google.com` (lines 204-209). **No debugging flags.** **P2:** ported. **Changed by fix/signin-freeze:** `cdp::sign_in` waits (3 min, Cancel) until the window is closed, then checks by itself; no "click OK" box any more. Tested with a stand-in process.
- [x] Session start (lines 242-285): refuse if `<profile>\lockfile` can't be deleted (now "Browser profile in use: close <Name> and retry."; a browser left by a dead run is closed first); delete `DevToolsActivePort`; wipe the staging dir `%APPDATA%\ClassroomSync\browser-downloads`; launch with `--remote-debugging-port=0 --disable-extensions [--headless=new] about:blank`; read the port and path from `DevToolsActivePort` (30 s, early-exit message); WebSocket **without an Origin header**; `Browser.setDownloadBehavior{allowAndName, staging, eventsEnabled}`; headless UA from `Browser.getVersion` with `HeadlessChrome`→`Chrome`, set per tab. **P2:** fake CDP + real headless Brave (busy profile refused, Origin-less connect).
- [~] Extra RAM-saving flags (**NEW**, brief): `--disable-gpu --disable-background-networking --disable-features=Translate,MediaRouter,OptimizationHints`. Sync session only, never the sign-in window. The Python test `test_only_generic_chromium_flags` gets updated to the new set. **P2:** done, plus `--disable-component-update --disable-default-apps --disable-sync --renderer-process-limit=2 --blink-settings=imagesEnabled=false` (`session::LEAN_FLAGS`). RAM numbers come in Phase 5.
- [x] Tab: `Target.createTarget(about:blank)` → `attachToTarget(flatten)` → UA override → `Page.enable` → `Page.navigate` (lines 374-389).
- [x] `download(url)` (lines 450-498): wait for `downloadWillBegin` with `frameId == targetId`, or the tab's `loadEventFired`. A page on `accounts.google.com` → `NotSignedIn`. Otherwise read `PAGE_STATE`: follow `next` (≤3 hops, same site); `error` → `Refused(text)`; status ≥400 → `Refused("HTTP n (<title>)")`; no download within `CLASSROOM_SYNC_BROWSER_TIMEOUT` (180) → None. Then wait for `downloadProgress` completed/canceled (≤ `CLASSROOM_SYNC_BROWSER_MAX_TIME` 3600). Stop → `cancelDownload` + `SyncCancelled`. The tab is always closed. **P2:** fake CDP (error pages, virus form, sign-in redirect, Stop → cancelDownload, 8 parallel) + real Brave.
- [x] `is_signed_in()`: `classroom.google.com` must **stay** on that host (lines 420-423).
- [x] `resolve(url)`: URL after redirects (second look for Docs behind bare Drive links, lines 660-670).
- [x] `fetch(url, start, end)`: `FETCH_JS` in a tab parked on `<origin>/robots.txt` (one per origin, per session); per-piece timeout max(600, start timeout) s; base64 bytes (lines 425-448). **P2:** one tab per origin (fake), 5 MB over 4 connections behind the warning form (real Brave).
- [x] Syncer side: lazy start on the first file to fetch; logs `  Starting <Name> (hidden): <exe>` + the snap warning; `is_signed_in()` once per session; `download_engine.prune()` once per session; **closed in `finally`** (lines 611-613, 630-644).
- [~] Kill guarantee: Python uses `atexit` (a hard kill leaves the browser behind, CLAUDE.md §8). Rust: a Drop guard **plus a Windows Job Object with `KILL_ON_JOB_CLOSE`**, so even Task Manager → End task kills the browser. **P2:** done. Verified on the real machine: hard-killing `classroom-sync.exe` mid-sync took its 2 Brave processes down within 3 s.
- [x] Parallel prefetch (`CLASSROOM_SYNC_BROWSER_PARALLEL` 1–4, default 1): a course's new **material** files, one fetch per Drive file ID, results keyed by manifest key (lines 947-975).
- [~] Auto mode fallback order: Drive precheck (`about.get`) → `DriveBlocked` → chromium if a browser exists (and is signed in, else `NotSignedIn`), else browser mode (D1); `on_mode_switch` → GUI saves `download_method` and shows the one-time explainer (lines 587-595, 617-628; `app.py:613-633`). **P1:** D1, no default-browser fallback; no Chromium browser → `NoBrowser`. Tested.
- [x] The 3-failures-in-a-row abort when nothing has downloaded yet (chromium message at lines 1034-1037). A `Refused` answer doesn't count.

### 1.8 Download engine (`download_engine.py`)
- [x] Probe bytes `0..piece-1`, follow `next` (≤3, `same_site`), `error`/401/403/404/410 → `Refused`, non-206 → None (fallback to a plain browser download).
- [x] 2 MB pieces; N workers take the next missing piece; strict validation (206, exact Content-Range, length, ETag + Last-Modified).
- [x] Retries: at once, then 1, 2, 4, 8, 16 s; then fail, the others stop.
- [x] Resume: `partial\<fileId>.part` (preallocated) + `<fileId>.json` `{version:1,url,total,validators,piece,done[]}`; a piece is recorded only after fsync; reused only if total, validators and piece match. **Same file format** (a half-finished Python download resumes in Rust).
- [x] Token-bucket limiter for the whole sync (KB/s); with a limit, piece = clamp(rate, 64 KB, 2 MB).
- [x] Logs `    resuming at N% (x MB of y MB)` and, for files ≥ 8 MB, `    ✓ X MB in N s (Y MB/s, k connection(s))`.
- [x] `prune()`: delete `partial\*` untouched for 30 days.
- [x] Content-Disposition `filename*` (RFC 5987) beats `filename` (`_filename`, lines 106-111).
- [~] Memory: Python holds a whole 2 MB piece as base64 plus decoded bytes. Rust: the same per piece (a CDP protocol limit) but a fixed write buffer, and never a whole file.

### 1.9 Legacy default-browser mode (`browser`)
- [-] Proposed drop (D1). If kept: `BrowserDownloader` (lines 400-443: Downloads snapshot, `webbrowser.open(new=2)`, temp suffixes, Firefox placeholder, 0.8 s stable size, 60 s start / 30 min max), `downloads_dir()` (registry `{374DE290-…}`), the "Browser downloads folder…" button, its 3-failures message (lines 1038-1044).

### 1.10 Naming / `sanitize()` (lines 151-163) — port **exactly**
1. Windows (and WSL on `/mnt/…`): `: ? * " < > | \ /` → `꞉ ？ ＊ ” ‹ › ｜ ⧵ ⁄`; elsewhere only `/` → `⁄`.
2. `[\x00-\x1f]` → space; then `\s+` (Python Unicode whitespace) → one space; strip.
3. Cut to `max_len` **code points** (not bytes), `rstrip(". ")`, empty → `untitled`.
4. Windows: if `name.split(".")[0].upper()` ∈ {CON, PRN, AUX, NUL, COM1-9, LPT1-9} → prefix `_`.
- [x] `Syncer._name`: cap 80 on Windows names, else 120 (line 516). `_file_name` (my files): cut the stem to `cap - len(ext)` when the ext is 1–16 chars.
- [x] Teacher file name = **Classroom title** + downloaded extension when it differs (Docs titles have none); a file Classroom gave no title (title = ID) takes the downloaded file's own name (lines 1051-1058).
- [x] Unit table: the same inputs through Python `sanitize()` and Rust, compared (Phase 5 golden). **P1:** `crates/core/tests/sanitize_table.json`, 180 rows from Python 3.13.

### 1.11 Manifest — see §2.2.

### 1.12 Failed-file memory (`_browser_skip`, lines 930-945; `_download_browser` 1020-1049)
- [x] `failed[key] = stamp`, `failed_at[key] = unix time` on failure; skip while the stamp is unchanged **and** under 24 h (`RETRY_FAILED_AFTER`); a missing `failed_at` (older builds) → retry now; my own files → only when the submission changes. **P1:** bug d9 fixed (failure presence, not stamp).
- [x] A network error that outlasts the engine's retries is **not** recorded (it resumes next sync) and logs `… (continues next sync)`.
- [x] Success clears `failed`/`failed_at` for the key. Skip log text at lines 994-996.
- [x] API mode doesn't record failures (unchanged behaviour; documented limitation).

### 1.13 GUI screens and controls (`app.py`)
- [x] Window title "Classroom Sync", 920 × min(830, screen−80), min 740×600, icon `app.ico`.
- [x] **Setup wizard** (no `credentials.json`): title "Welcome to Classroom Sync", subtitle, the 5 steps (lines 184-190), "Open Google Cloud Console" (`https://console.cloud.google.com/apis/credentials`), "Choose credentials.json…" (validates the `"installed"` key, copies to the config dir, then main screen + connect).
- [x] **Header**: title, account label ("Connecting…" → e-mail / "Signed in" / "Signed out"), Sign out.
- [x] **Save to** row: entry (saved on focus-out), Browse…, Open folder (creates it, opens Explorer).
- [x] **Courses**: scrollable checklist, All / None / Refresh, "Loading courses…", "No courses.".
- [x] **Options** (left→right as in Python): export combobox (Word / PowerPoint / Excel | PDF); Download method combobox (`METHODS` labels, lines 34-39); "Sign in to Google for downloads…" + state label (✓ signed in `#107c10` / ✗ not signed in `#c42b1c` / sign-in not checked / checking…); "Choose browser…" + "Using <Name>" / "No Chromium-based browser found"; Connections spin 1–16 + Speed limit entry + "KB/s" (clamped, junk keeps the saved value, saved on arrows/Enter/focus-out/Sync); checkboxes: Include announcements, Include archived courses (re-connects), Date in folder names (sorts by date), Sync automatically when app opens, Download my turned-in work, Also save attached but not turned in (indented); [D1] Browser downloads folder…; Windows: Sync when Windows starts. **NEW:** Theme (§1.21). **P3 deviations:** "About" button (Slint licence attribution, AboutSlint); `Sync now` has no "⟳" (no font the Slint renderer falls back to draws it).
- [x] Status text + determinate progress bar; "⟳   Sync now" (accent) and "Stop"; log view (monospace).
- [x] Sign-in state logic: ✗ if that browser's profile folder is missing, ✓ if `signed_in_browser` names it, else "sign-in not checked" (`app.py:552-570`). The sign-in button opens the window, then OK dialog, then checks `is_signed_in()` in the worker.
- [x] All dialogs and status texts verbatim (Appendix A).
- [~] Log view keeps the last 2,000 lines (**NEW**; Python's is unbounded). **2.0.1:** a **Copy** button puts them on the clipboard.
- [x] Worker thread + channel; the UI never touched from the worker (Python: queue polled every 100 ms).

### 1.14 Settings keys (`%APPDATA%\ClassroomSync\settings.json`, `app.py:45-61`)
`output` (Desktop\Classroom), `export` (office), `announcements` (false), `include_archived` (false), `date_prefix` (true),
`sync_on_open` (false), `download_method` (auto), `browser_path` (""), `signed_in_browser` (""), `connections` (4),
`speed_limit` (0), `include_submissions` (true), `include_drafts` (false), `downloads_dir` ("", D1),
`excluded_courses` ([]). **NEW:** `theme` ("system").
- [x] Migration: no `download_method` + `browser_mode: true` → `browser` (then → `chromium` if D1); `edge` → `chromium`. Unknown and old keys (`browser_mode`) are **kept** in the file and ignored. Saved as indented JSON on every change. **P1:** `edge`/`browser` → `chromium` done in the Syncer (`mode_alias`); settings file itself done in Phase 3 (`app/src/settings.rs`, tmp + rename save, bug d4).
- The real file today: `download_method: chromium`, `connections: 16`, `include_archived: true`, `browser_mode: true` (legacy), no submission keys yet (defaults apply).

### 1.15 Environment variables (`.env.example`, CLAUDE.md §5.6)
`CLASSROOM_SYNC_MODE`, `_BROWSER_PATH`, `_HEADLESS` (0 shows the window), `_BROWSER_TIMEOUT` (180), `_BROWSER_MAX_TIME` (3600),
`_BROWSER_PARALLEL` (1, clamp 1–4), `_CONNECTIONS` (clamp 1–16), `_SPEED_LIMIT` (KB/s), `_SUBMISSIONS`, `_DRAFTS`,
`_TEST_REAL_BROWSER` (tests).
- [x] Numbers parsed like `env_number` (`float`, empty or junk → the setting/default). `MODE` lower-cased and trimmed; unknown → SetupError listing the modes.
- [~] **NEW** `.env` loading (D2), with real env winning.

### 1.16 Log file
- **NEW**. Python has none (log only in the GUI box / CLI stdout). Rust: `%APPDATA%\ClassroomSync\sync.log`, appended, rotated at ~1 MB (one `.old` kept). **P3:** done (`app/src/logfile.rs`, tested); the GUI log view keeps the last 2,000 lines.

### 1.17 Autostart and `--auto`
- [x] `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\ClassroomSync = "<exe>" --auto`; the checkbox reads the real registry state (`app.py:86-119`).
- [x] `--auto`: connect, sync the ticked courses, close 1.5 s after Done; on errors close after 3 s; no modal dialogs (`app.py:597-668`).

### 1.18 Single instance / "browser window still open"
- Python has **no** single-instance guard (bug 3d-6). The only check is the profile `lockfile` (§1.7).
- [x] **NEW**: a named mutex `Local\ClassroomSync`. A second launch brings the first window forward (GUI) or exits silently (`--auto`).

### 1.19 Error messages
- [x] Every user-visible string ported verbatim (Appendix A). `SetupError` → warning dialog (`--auto`: log + close); `NotSignedIn` → offer the sign-in window; other errors → "Something went wrong — see the log below." + `ERROR: <Type>: <msg>`. **fix/signin-freeze:** other errors also show a box; no box runs on the UI thread; the "now downloads through its own hidden copy" explainer is a log line.

### 1.20 CLI (`classroom_core.py:1087-1109`)
- [x] Flags: `-o/--output PATH`, `-c/--course TEXT` (repeatable, case-insensitive substring), `--export office|pdf`, `--announcements`, `--include-archived`, `--no-date-prefix`, `--dry-run`. Mode from `CLASSROOM_SYNC_MODE` (default auto). Interactive sign-in. Prints the stats dict; `SetupError` → message + exit 1. **P1:** `cli/` crate, `classroom-sync.exe`.

### 1.21 Theme — **NEW** (requested 2026-12-05)
- [x] Setting `theme`: `system` (default) \| `light` \| `dark`; Options combobox "Theme: System / Light / Dark", applied live.
- [x] `system` follows Windows (`HKCU\…\Themes\Personalize\AppsUseLightTheme`; on Linux, the toolkit's/portal's color scheme) and **follows changes while the app runs**.
- [x] Title bar matches (Windows: immersive dark mode attribute via the windowing layer).
- [x] Status colours with dark variants: ✓ `#107c10` / dark `#6ccb5f`; ✗ `#c42b1c` / dark `#ff99a4`; muted text `#6b6b6b` / dark `#a0a0a0`. Contrast ≥ 4.5:1 checked in both themes. **P3:** `system` = winit theme `None` (follows Windows live); Light/Dark set the title bar via winit (start: window-attributes hook; later: `set_theme`). Live switching while running not clicked by hand.
- [x] The Python app ignores the extra key (its `Settings` keeps unknown keys), so a rollback is safe.

---

## 2. On-disk formats the Rust version must read unchanged

### 2.1 `%APPDATA%\ClassroomSync\` (`config_dir()`; Linux `$XDG_CONFIG_HOME/ClassroomSync`)
| Path | Format | Rust |
|---|---|---|
| `settings.json` | §1.14, `json.dumps(indent=2)` | read + write; keep unknown keys |
| `credentials.json` | Google client JSON, `{"installed": {client_id, client_secret, auth_uri, token_uri, redirect_uris…}}` | read |
| `token-v2.json` | google-auth authorized-user JSON: `token, refresh_token, token_uri, client_id, client_secret, scopes[7], universe_domain, account, expiry` | import `refresh_token` once into keyring; **never delete or rewrite** |
| `token.json` | v1 token (old scopes), unused | ignore |
| `browser-profile\<name>\` | Chromium user-data-dir (today: `brave`) | pass as `--user-data-dir`; never read inside it except `lockfile` / `DevToolsActivePort` |
| `browser-downloads\` | staging, wiped per session | same |
| `partial\<fileId>.part` + `.json` | §1.8 resume state | same format |

### 2.2 Output root (`O:\Desktop\Classroom` on the real machine)
- Layout as CLAUDE.md §1 (course → Materials / Assignments / Announcements → `YYYY-MM-DD title` → files, `_info.md`, `Turned in\`, `_not turned in yet\`).
- `.classroom-sync.json` (written to `.classroom-sync.tmp`, then renamed; `indent=1`):
  - `items`: `{itemId: "Course/Section/YYYY-MM-DD Title"}` (POSIX, relative to the root)
  - `files`: `{key: {path, modifiedTime? , itemUpdateTime?, migrated?}}`, key = `<itemId>:<fileId>` | `<itemId>:sub:<fileId>` | **bare `<fileId>` (old builds)**
  - `failed`: `{key: stamp}`, `failed_at`: `{key: unix int}`
- **The real manifest today: 264 items, 266 files, 5 failed. All keys are old-style (bare file ID)**: the 2026-12-05 Python migration has never run on it. The Rust port must carry the same migration (§3a) and must write a manifest the Python build can still read.
- A full sync right after switching must download 0 files: needs migration + `itemUpdateTime` adoption + the same naming.

---

## 3. Known bugs (confirmed in code; line numbers are the Python files)

**a. One Drive file in two posts re-downloaded every sync.** *Status: already fixed in the Python code on 2026-12-05.*
- The old keying lives in the pre-fix copy. The fix: per-post keys built at `classroom_core.py:744` and `807`; `_migrate_keys` at 546-557; lazy claim in `_entry` at 559-567; the `migrated` itemUpdateTime adoption at 934-935; tests at `tests/test_sync.py:613-663`.
- **Not yet run on real data** (the manifest is still all old keys).
- Rust: port the same migration. Golden test: old manifest → 0 downloads.

**b. No guard against saving a Google HTML page as a file.**
- `_download_browser` moves whatever arrived (`classroom_core.py:1051-1065`, chromium path 1004-1016, default-browser path 1018-1019). The API path writes whatever `get_media` returns (902-911).
- **Not found on disk today:** 243 files with a known extension, magic bytes checked, 0 mismatches; no file starts with `<!DOCTYPE html`/`<html`.
- Rust fix: sniff the first 512 bytes. If they start (after whitespace or a BOM) with `<!doctype html` / `<html` and the expected type isn't HTML (target extension not `.html`/`.htm`), don't move the file: `failed` + `failed_at`, log `    ! <title>: Google sent a web page instead of the file (sign-in or error page)`.

**c. Files saved without an extension.** *Not reproduced on disk.*
- "Isometric Projection.pptx" (814 KB), "CSE200 Project.docx", "project_report_template.docx" all have extensions and valid ZIP (`PK`) content. They are Google Slides/Docs (44-char IDs), exported correctly.
- Likely cause of what you saw: the log prints the **Classroom title, not the saved name**: `    ↓ Isometric Projection  (chromium)` (`classroom_core.py:999`), and Docs titles have no extension.
- Real latent cause: an uploaded Drive file whose own name has no extension gets none. The name extension comes only from `suggestedFilename`/Content-Disposition (1054-1058), and `FETCH_JS` doesn't return `Content-Type` for 206 answers (`cdp_browser.py:90-92`), so there's no MIME fallback.
- Rust fix: (1) log the final name after the download (`    ↓ Isometric Projection.pptx`); (2) when neither the title nor the server name has an extension, map `Content-Type` → extension (pdf, docx, xlsx, pptx, doc, xls, ppt, zip, png, jpg, mp4, m4a, txt, cpp…).
- Drive **folders** were checked too: `/folders/` links are kept as links (`classroom_core.py:390`), and none appear as files.
- Need from you: where did you see these names without an extension (the log, Explorer with "hide extensions", another folder)?

**d. Other bugs found**
1. **Crash on an announcement whose text is only whitespace.** `"  ".strip().splitlines()[0]` raises `IndexError` and aborts the whole sync (`classroom_core.py:714`). Fix: fall back to "Announcement".
2. **Untracked files can be overwritten.** `_unique` only checks names taken *this run* (529-537), not files on disk, so a new download can overwrite a same-named file already in the folder that the manifest doesn't know about. This happens after a lost manifest, or with a file the user put there. API mode overwrites via `part.replace` (911); browser modes via `shutil.move` (1065, copy-overwrite on Windows). Fix: also skip names that exist on disk. (Conflicts with "never delete my files".)
3. **An update deletes the old copy before the new one is in place** (`dest.unlink()` at 1061, then the move at 1065). A failed move loses the old file. Fix: write to a temp name, then replace atomically.
4. **Settings and token written non-atomically** (`app.py:81`, `classroom_core.py:250`). A crash mid-write → `settings.json` unreadable → silently reset to defaults (`app.py:66-69`). Fix: tmp + rename.
5. **`--auto` never exits in three cases:**
   - no course ticked (`app.py:459-463` returns without closing);
   - no `credentials.json` (the wizard opens at login, `app.py:656-657`);
   - an expired token opens an interactive Google sign-in tab at Windows login and waits 5 min (`app.py:449`, `interactive=True`).
   Fix: `--auto` is non-interactive; log and exit in all three.
6. **No single-instance guard.** Autostart plus a manual start run two syncs on one root: the manifest is last-writer-wins (`classroom_core.py:569-575`), and the second CDP session fails with "browser window is still open". Fix: named mutex (§1.18).
7. **Hard kill leaves the headless browser running** (`cdp_browser.py:263`, `atexit` only; known, CLAUDE.md §8). Fix: Job Object.
8. **The log box grows without limit** (`app.py:350-354`). Fix: 2,000-line ring + log file.
9. **A failure with no `updateTime` is retried every sync**: `failed_before is not None` is False when the stamp is `None` (`classroom_core.py:942`). Low impact.
10. **Two same-name courses without a section share one folder** (`course_folder_names`, 310-319; the course dir isn't `_unique`d). Their items still get separate folders. Fix: ` (2)` like items.
11. *(Behaviour, not a bug; keep)* Files recorded by browser mode (no `modifiedTime`) are re-downloaded **once** if you switch to API mode (891). Irrelevant for EWU (Drive blocked).

---

## 4. Existing tests (56 run, 1 skipped by default)

### `tests/test_sync.py` (engine + GUI; fakes: `Req`, `FakeDrive`, `FakeMediaDownload`, `FakeSession`, `fake_classroom`)
| Test | Covers |
|---|---|
| `ApiModeTest.test_layout_dates_names_and_second_run` | API mode: tree, Windows-safe names, Docs export, mtime = Drive modifiedTime, `_info.md` Points/Due/links, date-sorted folders, second run all unchanged, no browser |
| `BrowserModeTest.test_default_browser_mode` | default-browser mode: `.crdownload` → final file, unrelated Downloads files untouched, export URL + `authuser`, failed recorded, second run opens 0 tabs |
| `ChromiumModeTest.test_first_sync_then_resync_starts_no_browser` | chromium: 5 URLs, `authuser`, manifest entry shape, failed key, mtime = post updateTime, re-sync starts no browser |
| `…test_changed_post_is_downloaded_again_in_place` | changed post `updateTime` → updated, same path |
| `…test_parallel_downloads` | `BROWSER_PARALLEL` 3 / clamps (99→4, junk→1, 0→1); connections/speed settings; env wins + clamp |
| `…test_browser_path_setting_and_snap_warning` | `browser_path` passed to discovery, snap warning, "Starting Chromium (hidden)" log |
| `…test_failed_files_are_retried_a_day_later_with_googles_reason` | old failure without `failed_at` retried; "Google refused: …" log; skipped the same day (no browser); retried after 2 days |
| `…test_not_signed_in_stops_without_marking_files_failed` | `NotSignedIn`, no URLs, browser closed, no `failed` |
| `…test_three_failures_at_start_abort` | 3 failures in a row → SetupError "Sign in to Google for downloads", browser closed |
| `…test_stop_closes_browser` | Stop mid-download → `SyncCancelled`, browser closed |
| `FallbackTest.test_blocked_drive_switches_to_chromium` | auto + domainPolicy → chromium, `on_mode_switch`, one session reused |
| `…test_blocked_drive_and_not_signed_in` | auto + not signed in → `NotSignedIn`, no switch, closed |
| `…test_no_chromium_browser_uses_default_browser` | `NoBrowser` → `browser` mode |
| `…test_explicit_api_mode_does_not_fall_back` | `api` + blocked → `DriveBlocked` |
| `…test_auto_keeps_api_when_drive_works` | auto stays `api` |
| `…test_env_mode_override` | `edge` alias, env `MODE` wins (no Drive call), unknown mode → SetupError |
| `SubmissionTest.test_turned_in_work_both_modes` | API + chromium: TURNED_IN (cpp, zip, Doc→docx, link), RETURNED with grade + answer, CREATED skipped, 2 pages, real names, mtime = turn-in time, same file ID in 2 posts + submission → 3 files, 2nd sync 0 downloads |
| `…test_drafts_then_turned_in` | drafts folder, then turned in → new copy, draft kept |
| `…test_submissions_off_and_env` | off → no folders, no API call; env overrides |
| `…test_resubmitted_with_other_files_keeps_the_old_ones` | `main (2).cpp`, old kept |
| `…test_missing_own_file_is_remembered_until_the_submission_changes` | no daily retry for my files |
| `…test_old_manifest_keys_are_migrated_without_downloads` | bare-ID manifest → 0 downloads |
| `…test_old_duplicate_entry_goes_to_its_own_post` | the MKT 7101 case |
| `GuiTest.test_settings_migration` | `browser_mode` / `edge` → `download_method` |
| `GuiTest.test_gui_flow` | Using Brave, ✗/✓ states remembered, auto→chromium switch + saved, not-signed-in prompt, sign-in button check in the worker, connections/speed clamp + passed, drafts setting passed, Choose browser refuses Firefox, combobox saved, Sign out deletes profiles |

### `tests/test_cdp_browser.py` (`FakeCDP` websocket server started by a fake `Popen`, fake OS for discovery)
| Test | Covers |
|---|---|
| `CDPSessionTest.test_download_completes_and_browser_is_closed` | flags, no Origin header, `setDownloadBehavior` params, UA without Headless, tab closed, `Browser.close` last, clean exit, staging wiped |
| `…test_no_download_returns_none_after_timeout` | None after the start timeout, no cancel |
| `…test_redirect_to_sign_in_raises_quickly` | accounts.google.com → `NotSignedIn` < 1 s |
| `…test_error_pages_fail_fast_and_the_virus_warning_is_passed` | quota / 404 → `Refused` fast; virus form followed |
| `…test_fetch_runs_in_one_tab_on_the_files_site` | engine over `fetch()`: one tab on `robots.txt`, 11 pieces |
| `…test_is_signed_in` | both ways |
| `…test_stop_cancels_running_download` | `cancelDownload` + `SyncCancelled`, then close |
| `…test_parallel_downloads_are_matched_to_their_tab` | 8 downloads over 4 threads matched by `frameId` |
| `…test_error_inside_session_still_closes_browser` | context manager closes on an exception |
| `…test_missing_browser_is_a_setup_error` | `NoBrowser` |
| `…test_default_profile_is_per_browser` | `browser-profile\brave`, headful when asked |
| `…test_profile_in_use_is_refused` (Windows) | locked `lockfile` → SetupError, no launch |
| `…test_only_generic_chromium_flags` | exact flag set (update for the new flags) |
| `DiscoveryTest.test_windows` / `_nothing_found` / `_explicit_paths` / `_linux` / `_macos` / `_sandboxed` / `_browser_name` | discovery order and edge cases (§1.7) |
| `RealBrowserTest.test_real_browser` (opt-in, skipped) | real headless browser vs a local server: download, no-download page, quota/404, warning form, engine over the real `fetch()`, profile busy, not signed in |

### `tests/test_download_engine.py` (`FakeServer`: ranges over in-memory bytes)
`test_pieces_over_several_connections`, `test_resume_after_stop`, `test_changed_file_starts_over`,
`test_failed_requests_are_retried`, `test_gives_up_and_keeps_finished_pieces`, `test_drive_pages` (form followed,
quota/403 → Refused, off-site/200/no answer → None, `same_site`), `test_speed_limit`, `test_stop_while_waiting_for_the_limit`,
`test_filename` (Content-Disposition), `test_prune`.

### Tests the brief adds in Phase 5 (no Python equivalent)
- OAuth: the token response with the legacy scope alias. The Python version of this check was an ad-hoc script (CLAUDE.md §7), not in `tests/`.
- `.env` precedence, sanitize table vs Python, Python ↔ Rust golden tree/manifest/`_info.md`, bug fixes 3b–3d.

---

## 5. Baseline numbers (Python)
| Metric | Python | How |
|---|---|---|
| exe size | **37.8 MB** (`dist\ClassroomSync.exe`, 2026-12-04, PyInstaller onefile + UPX) | measured |
| RAM idle, peak sync, browser peak, startup | not measured yet | Phase 5, same fake 300-file sync for both |

---

## Appendix A — user-visible strings (port verbatim)
Engine (`classroom_core.py`):
- sign-in: 230, 233, 242-245, 247
- Drive errors: 341-351
- unknown mode: 580
- default-browser mode log: 598
- fallback logs: 623-627
- snap warning: 636-637
- listing errors: 687, 700
- per-file logs: 734, 859-862, 899, 919, 994-996, 999, 1026, 1029-1030
- 3-failure aborts: 1034-1044

CDP (`cdp_browser.py`):
- install hints: 45-56
- not signed in: 60-63
- Firefox refused: 179-180
- no browser: 194-195
- window still open: 249-250
- browser closed / didn't start: 268-271
- fetch errors: 441, 445

Engine (`download_engine.py`): 135, 179-180, 210-211, 241.

GUI (`app.py`):
- setup wizard: 180-197, 207-210
- header: 229, 500
- course list: 266, 410
- status and log: 445, 462, 470, 493, 595, 606, 638-639, 647-648, 652, 665-666
- sign-out dialogs: 503-507
- browser sign-in: 512, 520-521
- choose browser: 536, 540
- downloads folder: 370
- sign-in states: 558-559, 566-567
- mode-switch dialogs: 620-633
