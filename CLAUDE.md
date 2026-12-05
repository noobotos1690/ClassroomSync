# CLAUDE.md — Classroom Sync

Context for AI coding assistants (Claude Code etc.) working on this repo.
Read this fully before changing anything; the "Hard-won lessons" section explains
why several non-obvious pieces of code exist.

---

## 1. What this project is

**Classroom Sync** is a standalone **Windows desktop app** (Python + Tkinter, packaged
as a single `ClassroomSync.exe` with PyInstaller) that mirrors a student's
**Google Classroom** to an offline folder on the Desktop.

Owner: Ashfaq, a CS/business university student at **EWU** (East West University, Bangladesh).
The university account is a Google Workspace account with **Drive API access for
third-party apps disabled by the admin** (see §6.3). Default browser is **Brave**.

### User requirements (original, non-negotiable)
1. One **folder per course**, named **exactly like the course** in Classroom.
2. Inside, **Materials** and **Assignments** separated.
3. Everything attached is **downloaded for offline use**.
4. Each material/assignment keeps its **Classroom title**, and items are **sorted by date**.
5. It must be a **single-click standalone app for Windows**, not a script the user runs by hand.

### Output layout
```
<Desktop>\Classroom\                         ← default root (user-changeable)
  .classroom-sync.json                       ← sync manifest (see §5.4)
  <Course name>\
    Materials\
      2026-09-01 Lecture 1\                  ← "YYYY-MM-DD <title>" (posting date)
        _info.md                             ← posted/due date, description, links
        Lecture 1.pdf
        Slides.pptx                          ← Google Slides exported
    Assignments\
      2026-09-05 Lab 1\
        _info.md                             ← includes Due date + Points, and "## My submission"
        Lab1.docx                            ← teacher's attachment, named after its Classroom title
        Turned in\                           ← my own work (option, default on; §5.8)
          main.cpp                           ← ORIGINAL file names + extensions
          Report draft.docx                  ← a Google Doc: exported, extension added
          _not turned in yet\                ← attached but not turned in (option, default off)
    Announcements\                           ← only if the option is enabled
```
- The date prefix makes any file manager sort items chronologically. It can be turned off in Options.
- File and folder **mtimes are set to the real Classroom/Drive dates**, so "Sort by modified" works too.
- YouTube videos, Google Forms, web links, Drive folders (in browser mode), and
  non-downloadable files become **clickable links in `_info.md`**.

---

## 2. Repository layout

| File | Role |
|---|---|
| `classroom_core.py` | **Engine.** Auth, Classroom/Drive API calls, naming, manifest, all download modes. GUI-agnostic; also has a CLI `main()`. |
| `cdp_browser.py` | **Built-in browser mode `chromium`** (§5.5): finds any installed Chromium-based browser, runs a dedicated hidden profile over CDP. Engine-side, no Tk. |
| `download_engine.py` | **Segmented, resumable downloads** (§5.7) for `chromium` mode: pieces over several connections, resume state, speed limit, retries. Transport-agnostic: never sees cookies or CDP. |
| `app.py` | **Tkinter GUI.** Setup wizard, main window, settings, autostart, background worker thread. |
| `tests/` | `unittest` suite with fakes (§7): `test_cdp_browser.py` (fake CDP server + fake-OS discovery), `test_download_engine.py` (fake range server), `test_sync.py` (engine + GUI). |
| `.env.example` | Documents the `CLASSROOM_SYNC_*` environment variables (§5.6). The app reads real env vars only, not `.env` files. |
| `build.bat` | **One-time Windows build.** Creates `.build-venv`, installs deps, runs PyInstaller, and copies the exe to the Desktop. Must keep **CRLF** line endings. |
| `requirements.txt` | `google-api-python-client>=2.100`, `google-auth-oauthlib>=1.2`, `sv-ttk>=2.6`, `websocket-client>=1.6` |
| `app.ico` | App icon (green rounded square, board + down-arrow), multi-size 16–256. |
| `README.md` | End-user instructions (build, Google Cloud setup, browser mode, troubleshooting). Also CRLF. |
| `CLAUDE.md` | This file. |

Legacy: an earlier `classroom_sync.py` (a Linux-only CLI, v1) was superseded by
`classroom_core.py` and isn't part of this package.

---

## 3. How to build and run

### End user (Windows)
1. Unzip and double-click `build.bat`. It:
   - kills any running `ClassroomSync.exe` (otherwise Windows locks the file and the Desktop copy fails without an error, which happened once),
   - finds Python ≥ 3.10 via `py -3`, then `python`, and checks that `tkinter` exists,
   - creates `.build-venv`, installs `requirements.txt` + `pyinstaller`,
   - runs:
     ```
     PyInstaller --noconfirm --clean --onefile --windowed --name ClassroomSync
       --icon app.ico --add-data "app.ico;." [--add-data credentials.json;.]
       --collect-data googleapiclient --collect-data sv_ttk app.py   (log → build.log)
     ```
   - copies `dist\ClassroomSync.exe` to the real Desktop (resolved via PowerShell
     `[Environment]::GetFolderPath('Desktop')`, so OneDrive or redirected Desktops work).
2. If a `credentials.json` sits next to `build.bat`, it is **bundled into the exe**
   (only acceptable for the user's private copy).

`--collect-data googleapiclient` is **required**. `build()` uses the static discovery
JSON documents shipped inside googleapiclient, and the exe fails without them.

### Developer
```bash
pip install -r requirements.txt
python app.py              # GUI
python app.py --auto       # sync immediately, then close (used by autostart)
python classroom_core.py --help   # CLI (mode via CLASSROOM_SYNC_MODE)
python -m unittest discover -s tests -v                       # all tests, fakes only
CLASSROOM_SYNC_TEST_REAL_BROWSER=1 python -m unittest tests.test_cdp_browser   # + real headless browser
```

**Cross-building is not possible from Linux.** PyInstaller can't cross-compile, and in
the original cloud workspace, downloading a Windows Python (python.org, NuGet, GitHub
release assets) was blocked by the network allowlist. Always build on Windows.

---

## 4. Google Cloud / OAuth setup (user does this once)

Project: **"Classroom Wrapper"** (`classroom-wrapper-516608`) on the user's Google account.
1. Enable the **Google Classroom API** and the **Google Drive API**.
2. Google Auth Platform → **Get started**: app name "Classroom Sync", Audience **External**.
3. **Audience → Test users**: add the Classroom (university) email.
4. **Clients → Create client → Desktop app**, then Download JSON.
5. In the app, use **Choose credentials.json…**. The file is copied to `%APPDATA%\ClassroomSync\credentials.json`.
6. Optional: **Audience → Publish app**. In *Testing* status, refresh tokens expire after 7 days.

At sign-in the user sees "Google hasn't verified this app". That's expected; they click Continue and **tick all permission boxes**.

### Scopes (`classroom_core.SCOPES`)
```
classroom.courses.readonly
classroom.coursework.me.readonly
classroom.courseworkmaterials.readonly
classroom.announcements.readonly
drive.readonly
openid
userinfo.email          ← to learn the account e-mail for browser-mode authuser=
```
Changing the scope set requires a fresh sign-in. That's why the token file is
versioned (`token-v2.json`). **Bump the filename again whenever SCOPES change.**

---

## 5. Architecture

### 5.1 `classroom_core.py` (engine)

| Area | Functions / classes |
|---|---|
| Paths | `resource_path()` (PyInstaller `_MEIPASS`-aware), `config_dir()` (`%APPDATA%\ClassroomSync` or `$XDG_CONFIG_HOME/ClassroomSync`), `desktop_dir()` (Windows: `SHGetFolderPathW` CSIDL `0x0010`; Linux: `xdg-user-dir`), `default_output_dir()` (Desktop\Classroom), `downloads_dir()` (Windows: registry `User Shell Folders\{374DE290-123F-4565-9164-39C4925E467B}`), `client_secrets_path()` (config dir first, then bundled copy) |
| Auth | `get_credentials(interactive)` → loads/refreshes `token-v2.json`, else runs `InstalledAppFlow.run_local_server(port=0, timeout_seconds=300, authorization_prompt_message="")`; `sign_out()`; `_ensure_std_streams()` |
| Services | `build_services(creds)` → (classroom v1, drive v3); `account_email(creds, drive)` (OpenID userinfo first, Drive `about` as fallback); `list_courses()` (`studentId="me"`, ACTIVE [+ARCHIVED]); `course_folder_names()` |
| Errors | `SetupError` (user must act), `DriveBlocked(SetupError)` (admin policy), `SyncCancelled`; `http_error_info()`, `explain_drive_error()`, `is_policy_block()`, `drive_precheck()` |
| Naming | `sanitize()` (see §6.5), `parse_time()`, `set_mtime()` |
| Browser mode | `browser_download_url()`, `BrowserDownloader` (see §5.3) |
| Engine | `Syncer` (see below) |

**`Syncer(classroom, drive, root, *, export, announcements, date_prefix, dry_run, log, progress, stop_event, mode, downloads, email, on_mode_switch, browser_path, connections, speed_limit, submissions=True, drafts=False)`**
- `mode` is one of `MODES = ("auto", "api", "chromium", "browser")` (`edge` is an alias of `chromium`), default `"auto"`; `CLASSROOM_SYNC_MODE` overrides it. `on_mode_switch(new_mode)` gets the mode it switched to.
- `run(courses)`:
  1. `auto` and `api` run `drive_precheck`. On `DriveBlocked`, `api` re-raises (no fallback). `auto` calls `_fallback_mode()`:
     **chromium** if `cdp_browser.find_browser(browser_path)` finds a Chromium-based browser and its profile is signed in. If a browser exists but isn't signed in, it raises `NotSignedIn`. It picks **browser** (the old default-browser mode) only on `NoBrowser`. Then it calls `on_mode_switch(mode)`.
  2. For each course: lists Materials, Assignments (and Announcements), sorts by `creationTime`, then (with `submissions`)
     lists **my** submissions in one paged call (§5.8), then runs `_sync_item` for each.
  3. Saves the manifest after every course (so a crash or Stop resumes cleanly). The `finally` also closes the CDP session.
  4. Returns stats `{new, updated, unchanged, failed, submitted}`. `submitted` = how many of new + updated were my own files;
     the GUI's Done line says "… (N of them my turned-in files)".
- `_sync_item`: picks or reuses the item folder, handles each material (`driveFile` → API or browser download; `youtubeVideo`, `link`, `form` → links via `_links()`), runs `_sync_submission` for an assignment with a submission, writes `_info.md` (only if its content changed), and sets the folder mtime.
- `_download` (API mode): handles shortcuts (follows `targetId`), folders (recursive via `files.list`), and Google-native files (export, per the `EXPORTS` map: office → docx/xlsx/pptx, drawing → pdf; or everything → pdf). Other `google-apps.*` types return False and become a link. Binaries use `get_media`. It writes to `*.part` and then `replace()`s the target, sets the mtime to Drive `modifiedTime`, and on a 403 logs the file name + reason and explains each new reason **once**.
- `_download_browser` (browser **and** chromium modes): see §5.3/§5.5. `_browser_skip()` is the shared "unchanged / failed before" rule. In chromium mode the file comes from `_fetch_chromium()` (§5.5, §5.7).
- Progress: the `progress(frac, label)` callback, where frac = (course_idx + item_idx/items)/courses.
- Cancellation: `stop_event` is checked between items, materials, and download chunks.

### 5.2 `app.py` (GUI)
- **Threading model:** all network work runs in one daemon thread (`_run_bg`). The thread
  never touches Tk; it posts `(kind, data)` to a `queue.Queue`. `_poll()` (every 100 ms)
  dispatches to `_on_<kind>` handlers on the UI thread. Message kinds: `log`, `progress`,
  `connected`, `mode_switched` (data = new mode), `signin_checked`, `not_signed_in`, `done`, `cancelled`, `setup_error`, `error`.
- **Screens:**
  - `show_setup()` is the first-run wizard. It has 5 steps, an "Open Google Cloud Console" button, and "Choose credentials.json…", which validates that the JSON has an `"installed"` key (i.e. a Desktop-app client).
  - `show_main()` has the header (account email + Sign out), the "Save to" row (Browse / Open folder), a scrollable course checklist (All / None / Refresh), Options, a progress bar, Sync now / Stop, and a log box.
- **Settings** (`%APPDATA%\ClassroomSync\settings.json`, class `Settings`):
  `output`, `export` (`office`|`pdf`), `announcements`, `include_archived`, `date_prefix`,
  `sync_on_open`, `download_method` (`auto`|`api`|`chromium`|`browser`), `browser_path` (`""` = auto-detect), `signed_in_browser`, `connections` (1–16, default 4), `speed_limit` (KB/s, 0 = none), `include_submissions` (default True, checkbox "Download my turned-in work"), `include_drafts` (default False, the indented checkbox under it, "Also save attached but not turned in"), `downloads_dir` (`""` = auto), `excluded_courses`.
  Courses are stored as **excluded** IDs so that newly joined courses are ticked by default.
  Migration: an old `browser_mode: true` with no `download_method` becomes `"browser"`, and anything else becomes `"auto"`. `"edge"` becomes `"chromium"`.
  The old key stays in the file and is ignored.
- **Download method** combobox (`METHODS`: Automatic / Google API / Built-in browser / Default browser (old)), "Choose browser…" + "Using <Name>", and
  **"Sign in to Google for downloads…"**: `cdp_browser.open_sign_in(browser_path)`, then an OK dialog, then `is_signed_in()` in the
  worker thread, which shows ✓/✗ (`signin_checked`). `NotSignedIn` during a sync posts `not_signed_in`, which stops the sync
  and offers the sign-in window. **Sign out** also offers to delete `browser-profile` (all browsers).
- The Options row has `minsize` = its requested height, so the log box shrinks instead of the options being clipped. The window
  opens 920 × min(830, screen height − 80), which leaves the log about 3 lines (≈54 px, measured on Windows 10 at 1080p).
  It was 760 until the two submission checkboxes were added: at 760 the log shrank to 1 px. Re-measure after adding options.
- "Connections" (`ttk.Spinbox` 1–16) and "Speed limit … KB/s" (a plain `ttk.Entry`: sv_ttk's spinbox arrows are too wide
  for that row) feed the download engine (§5.7). `_save_limits()` clamps typed values, keeps the saved one for junk, and
  runs on arrows, Enter, focus-out and at Sync now (a value typed without Enter still counts).
- **Autostart:** the "Sync when Windows starts" checkbox writes
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\ClassroomSync = "<exe>" --auto`.
- **`--auto` mode:** connects, syncs, and closes itself 1.5 s after finishing. It shows no modal dialogs and closes on errors too.
- **Theme:** `sv_ttk` light theme (Windows 11 look), with plain ttk as a fallback. The big Sync button uses `Accent.TButton`.

### 5.3 Default-browser download mode (old EWU workaround, now last resort)
Superseded by the built-in browser mode (§5.5). `auto` picks it only when no Chromium-based browser is installed.
Used when the Workspace admin has disabled Drive apps. The user's own signed-in browser can
still download the files, so the app automates exactly what the user would do by hand:
1. `browser_download_url(drive_file, export, email)` builds the URL from the Classroom
   `driveFile.alternateLink` (the Drive API can't be used to get the mime type):
   - `/document/` → `https://docs.google.com/document/d/{id}/export?format=docx|pdf`
   - `/spreadsheets/` → `…/spreadsheets/d/{id}/export?format=xlsx|pdf`
   - `/presentation/` → `…/presentation/d/{id}/export?format=pptx|pdf`
   - `/drawings/` → `…/drawings/d/{id}/export?format=pdf`
   - forms, folders, Sites, Jamboard → `None` (kept as a link)
   - anything else → `https://drive.usercontent.google.com/download?id={id}&export=download&confirm=t` (`DRIVE_FILE_URL`): Drive's file host directly, because `drive.google.com/uc` redirects there and **drops `confirm=t`** (§6.10)
   - always appends `&authuser=<email>` so the right account is used when several are signed in. `confirm=t` skips the large-file virus-scan page.
2. `BrowserDownloader.fetch(url, stop_event)`:
   - snapshots the Downloads folder, calls `webbrowser.open(url, new=2)` (Chromium closes download-only tabs by itself),
   - polls every 0.5 s for **new** files, ignoring temp files (`.crdownload`, `.part`, `.partial`, `.tmp`, `.download`, `.opdownload`, `Unconfirmed *`, `desktop.ini`) and Firefox's empty placeholder that sits next to `name.part`,
   - accepts a file once its size is non-zero and stable for 0.8 s,
   - times out if no download has started within **60 s** (`start_timeout`), with an overall cap of **30 min** (`max_time`).
3. `_download_browser` moves the file into the item folder, named
   **`<Classroom title>` + the downloaded file's extension** (Google Docs titles have none). Then it:
   - sets the mtime to the item's `updateTime`,
   - records `{path, itemUpdateTime}` in the manifest,
   - re-downloads only if the post's `updateTime` changes,
   - after a failure, records `failed[key] = updateTime` and `failed_at[key]` (Unix time; key = `<itemId>:<fileId>`, §5.4) and **doesn't retry** until the post changes or a day has passed (`RETRY_FAILED_AFTER`), so locked files don't cost time on every sync but a quota error clears by itself. An entry without `failed_at` (older builds) is retried at once. In chromium mode, a network error that outlasts the engine's retries is **not** recorded: the next sync resumes the file.
   - if the **first 3 files all fail with no answer at all**, raises `SetupError` with guidance (browser not signed in, "Ask where to save" turned on, wrong Downloads folder). In chromium mode a file Google answered with an error page or status (logged as `Google refused: <reason>`) doesn't count.
4. Downloads are **sequential**, so any new file in Downloads is attributed to the current URL. The user mustn't download other things during a sync.

### 5.4 Manifest (`<root>\.classroom-sync.json`)
```json
{
  "items":  { "<itemId>": "Course/Materials/2026-09-01 Lecture 1" },
  "files":  { "<itemId>:<driveFileId>": { "path": "…/Lecture 1.pdf",       // a teacher's file in that post
                                          "modifiedTime": "…"          // API mode
                                          /* or "itemUpdateTime": "…"     browser mode */ },
              "<itemId>:sub:<driveFileId>": { "path": "…/Turned in/main.cpp",   // my own file (§5.8)
                                              "itemUpdateTime": "<submission updateTime>",
                                              "modifiedTime": "…" /* API mode */ } },
  "failed": { "<same key>": "<post or submission updateTime>" },  // browser modes only
  "failed_at": { "<same key>": 1796000000 }   // when it failed (Unix time); retried a day later (not my own files)
}
```
- **Keys are per post** (`<itemId>:<fileId>`), so one Drive file attached to two posts, or to a post and my submission, gets
  separate entries and files (§6.11). `_entry(table, key, fid)` reads them.
- **Migration** (`_migrate_keys`, in the constructor; older builds keyed `files`/`failed`/`failed_at` by the bare file ID):
  1. each old `files` entry is moved to `<itemId>:<fileId>` of the item whose folder (`items`) contains its path, and marked
     `"migrated": true`;
  2. an old entry no folder matched, and old `failed`/`failed_at` entries, are claimed by the first **material** key that asks
     (`_entry`; never a `:sub:` key, older builds had no submissions);
  3. `_browser_skip` takes a `migrated` entry's `itemUpdateTime` over from the post on first sight (the old duplicate bug
     could have stored the *other* post's time), so migration never re-downloads a file that's on disk. Cost: a post
     edited between the last old-build sync and the first new one isn't re-fetched until it changes again.
  The other post of an old duplicate pair gets its own, new download (with the bug it often never had a file).
- Item folders are **reused by ID**, so a renamed title or a toggled date prefix doesn't create duplicates.
- A file recorded by API mode (`modifiedTime`) is treated as present and unchanged in browser mode.
- Paths are stored POSIX-style, relative to the root. Writes go to a temp file and then `replace()`.
- `chromium` mode writes exactly the same entries as browser mode (`itemUpdateTime`, `failed`, `failed_at`), so the two modes are interchangeable on an existing folder.
- Unfinished `chromium`-mode downloads are kept outside the root, by Drive file ID: `%APPDATA%\ClassroomSync\partial\<fileId>.part` + `<fileId>.json` (§5.7).
  That key stays the bare file ID (`:` is illegal in Windows names), so `_prefetch_cdp` fetches a file attached to two
  posts only once; the second post fetches it in the normal in-order pass.

### 5.5 Built-in browser mode, `chromium` (`cdp_browser.py`, preferred EWU workaround)
**Any installed Chromium-based browser** (Edge, Chrome, Brave, Chromium, Vivaldi) runs on a **dedicated profile per browser**
(`%APPDATA%\ClassroomSync\browser-profile\<name>`), headless, driven over the Chrome DevTools Protocol. The user signs in
to Google **once, by hand**, in a normal window on that profile. There are no tabs, no focus stealing, and no Downloads-folder
guessing. The mode is called `chromium`. `edge` (the name of the first, Edge-only version) is still accepted as an alias in
`CLASSROOM_SYNC_MODE`, in the `mode=` argument (`MODE_ALIASES`) and in `settings.json`.
- **Discovery** `find_browser(preferred="") → (name, exe)`, first match wins (why: §6.9):
  1. `CLASSROOM_SYNC_BROWSER_PATH`, then `preferred` (the `browser_path` setting set by "Choose browser…"), if the file exists.
     A Firefox-family exe raises `SetupError` (Firefox has no CDP).
  2. **Windows:** registry `App Paths`, HKCU then HKLM, for `msedge.exe`, `chrome.exe`, `brave.exe`, `chromium.exe`,
     `vivaldi.exe`. Then `<ProgramFiles | ProgramFiles(x86) | LOCALAPPDATA>\<vendor>\Application\<exe>` in the same
     browser order. Chromium for Windows ships `chrome.exe` under `Chromium\`. Every candidate must **exist**.
  3. **Linux:** `shutil.which` for `google-chrome`, `google-chrome-stable`, `chromium`, `chromium-browser`, `brave-browser`,
     `microsoft-edge`, `vivaldi`. Regular packages sort before snap/flatpak ones (`sandboxed()`).
  4. **macOS** (written, not tested): `/Applications/<App>.app/Contents/MacOS/<App>`.

  If nothing is found it raises `NoBrowser(SetupError)` with per-OS install hints (`winget install Google.Chrome` /
  `winget install Hibbiki.Chromium`, distro packages). Discovery is faked in tests through `PLATFORM`, `_exists`,
  `_app_paths` and `shutil.which`.
- `browser_name(exe)` → `edge` | `chrome` | `brave` | `chromium` | `vivaldi` (or the exe stem). This is the profile folder name,
  because profiles aren't portable between browsers. `check_browser(exe)` validates a user's pick (refuses Firefox).
  `sandboxed(exe)` returns True if the path is under `/snap/` or `flatpak`, or the exe is a `#!` wrapper running one.
- `open_sign_in(preferred)`: plain launch `--user-data-dir=<profile> --no-first-run --no-default-browser-check <ServiceLogin URL>`.
  It has no debugging port and returns the browser name. We never type credentials or read cookies.
- `CDPSession(exe=None, profile=None, headless=None)` (context manager; `start()`/`close()`). `exe` defaults to
  `find_browser()`, and `profile` to `profile_dir(browser_name(exe))`.
  - refuses to start if `<profile>\lockfile` can't be deleted (Windows keeps it locked while a browser runs on the
    profile, e.g. the sign-in window is still open). Otherwise the launch would hand off to that visible window.
  - launches with **generic Chromium flags only**: `--user-data-dir=<profile> --no-first-run --no-default-browser-check
    --remote-debugging-port=0 --disable-extensions [--headless=new] about:blank` (a test enforces this list). It reads
    the port and ws path from `<profile>\DevToolsActivePort` (deleted beforehand) and connects with `websocket-client`
    **without an Origin header** (`suppress_origin=True`). So **no `--remote-allow-origins`** is needed, and web pages
    can't talk to the port. Chromium binds it to 127.0.0.1.
  - one reader thread: responses by `id`, plus stored events (`Browser.downloadWillBegin`, `Browser.downloadProgress`
    except `inProgress`, `Page.loadEventFired`). `send()` is thread-safe, so several downloads can share a session.
  - headless: UA from `Browser.getVersion` with `HeadlessChrome` → `Chrome`, applied per tab via `Network.setUserAgentOverride`.
  - `Browser.setDownloadBehavior(allowAndName, downloadPath=%APPDATA%\ClassroomSync\browser-downloads, eventsEnabled)`.
    Files are staged under their **guid**. The staging dir is wiped on start and close.
  - `close()`: `Browser.close` (flushes cookies), wait, kill if needed. It is also registered with `atexit` so closing the app
    mid-sync doesn't leave a debuggable browser behind.
- Per tab (`_open`): `Target.createTarget(about:blank)` → `attachToTarget(flatten)` → UA override → `Page.enable` → `Page.navigate`.
- `download(url, stop_event)` → `(staged path, suggestedFilename)` or `None`:
  - waits for `downloadWillBegin` whose `frameId == targetId`, or for that tab's `loadEventFired`. A page that loads on
    **accounts.google.com** raises `NotSignedIn` at once.
  - any other page that loads is read with `PAGE_STATE` (`READ_PAGE` + the navigation's `responseStatus`), by structure, not
    words (Google translates them): Drive's virus-scan `form#download-form`, an old `a#uc-download-link` with `confirm=`, or a
    `"downloadUrl"` → navigate there (≤ 3 hops, same host or Google's only); a `.uc-error-subcaption`/`.uc-error-caption` text
    or a status ≥ 400 → `download_engine.Refused(<Google's words>)` **at once** instead of waiting for the timeout.
  - no download within `CLASSROOM_SYNC_BROWSER_TIMEOUT` (180 s) → `None`.
  - then waits for `downloadProgress` `completed`/`canceled` (≤ `CLASSROOM_SYNC_BROWSER_MAX_TIME`, 3600 s). `stop_event`
    is checked every 0.5 s and raises `SyncCancelled`. Unfinished downloads get `Browser.cancelDownload`. The tab is always closed.
- `is_signed_in()`: loads classroom.google.com and returns True only if it **stays on classroom.google.com** (via `resolve(url)`,
  the URL after redirects).
- `fetch(url, start, end, stop_event)` → `download_engine`'s answer dict. Runs `FETCH_JS` (`fetch()` with a `Range` header,
  `credentials: 'include'`, `cache: 'no-store'`, `AbortSignal.timeout`) via `Runtime.evaluate` in a hidden tab parked on
  `<origin>/robots.txt` (one per site, kept for the session), so the request is **same-origin** (no CORS) and the browser adds
  its own cookies, which never reach Python. Bytes come back base64; an HTML answer is read with `READ_PAGE`. A piece must
  arrive within max(600 s, the start timeout). `send(..., stop_event)` polls Stop every 0.5 s.
- Syncer side: `Syncer(..., browser_path=<setting>)`. `_cdp()` calls `find_browser(browser_path)` and logs
  `Starting <Name> (hidden): <exe>`. It logs a **warning if `sandboxed(exe)`**. It starts **one session per sync, lazily**
  (on the first file that needs fetching) and checks `is_signed_in()` once (≈5–10 s), so an unchanged re-sync starts no browser.
  Naming, manifest, failed-memory and the 3-failures abort are shared with browser mode in `_download_browser`. The file
  name is the Classroom title + the extension of `suggestedFilename` (or of the engine's Content-Disposition name); a file
  Classroom gave no title (its title is the ID) is named after the downloaded file.
- `_fetch_chromium(url, fid)`: a Drive file (`DRIVE_FILE_URL`) goes through `download_engine.download` (§5.7) into
  `partial\`; `None` from it (no ranges, or no answer) falls back to `download()`. Docs exports always use `download()`.
  On `Refused` for a Drive file it takes a **second look**: `resolve("https://drive.google.com/open?id=…")` leads a Google Doc
  to its editor (Drive's file host refuses a Doc's ID), and that Doc's export is downloaded. Otherwise `Refused` is logged
  as `! <title>: Google refused: <reason>`.
- `CLASSROOM_SYNC_BROWSER_PARALLEL` > 1: `_prefetch_cdp()` downloads a course's new files concurrently (one tab each, same
  session) before the normal in-order pass, which then files them.
- GUI: "Choose browser…" (cancel offers to go back to auto-detect), "Using <Name>", and the last known sign-in state.
  The state is ✗ if that browser's profile folder doesn't exist, ✓ if the `signed_in_browser` setting names it, and
  "sign-in not checked" otherwise.

### 5.6 Environment variables
| Variable | Default | Meaning |
|---|---|---|
| `CLASSROOM_SYNC_MODE` | (GUI setting; CLI `auto`) | `auto` \| `api` \| `chromium` \| `browser` (`edge` = `chromium`). Overrides the setting. |
| `CLASSROOM_SYNC_BROWSER_PATH` | auto-detect | Full path to a Chromium-based browser exe. Beats the "Choose browser…" setting. Firefox is refused. |
| `CLASSROOM_SYNC_HEADLESS` | `1` | `0` shows the CDP browser window (debugging). |
| `CLASSROOM_SYNC_BROWSER_TIMEOUT` | `180` | Seconds to wait for a download to *start* (chromium mode; an error page fails at once). |
| `CLASSROOM_SYNC_BROWSER_MAX_TIME` | `3600` | Seconds a single browser download may take. |
| `CLASSROOM_SYNC_CONNECTIONS` | (GUI setting, `4`) | Connections (parallel range requests) per Drive file, clamped to 1–16 (§5.7). Overrides Options → Connections. |
| `CLASSROOM_SYNC_SPEED_LIMIT` | (GUI setting, `0`) | Speed cap for the whole sync in KB/s; `0` = unlimited (§5.7). Overrides Options → Speed limit. |
| `CLASSROOM_SYNC_BROWSER_PARALLEL` | `1` | Concurrent `chromium`-mode downloads, clamped to 1–4. |
| `CLASSROOM_SYNC_SUBMISSIONS` | (GUI setting, `1`) | `1`\|`0`: download my own turned-in work (§5.8). `0` also skips the submissions API call. Read with `env_number`; junk = the setting. |
| `CLASSROOM_SYNC_DRAFTS` | (GUI setting, `0`) | `1`\|`0`: also save attached-but-not-turned-in files to `Turned in\_not turned in yet\`. |
| `CLASSROOM_SYNC_TEST_REAL_BROWSER` | unset | `1` runs `RealBrowserTest` (tests only). |

### 5.7 Download engine (`download_engine.py`)
Segmented, resumable downloads for `chromium` mode, after the ideas of Mister Download Manager's engine
(github.com/anefzaoui/misterdownloadmanager, `crates/engine`: planner, limiter, state, sites/gdrive). That code is
**GPL-3.0, so nothing was copied**; keep it that way (re-implement, never translate).
- `download(fetch, url, key, part_dir, *, connections, limiter, stop_event, log, piece)` → `(part file, server file name)`,
  `None` (no ranges / no answer: use another way), or raises `Refused` / `SyncCancelled` / the last error.
  - **Probe**: bytes `0..piece-1`. An HTML answer's `next` (Drive's virus-scan form) is followed (≤ `MAX_HOPS`, only to the
    same host or `*.google.com` / `*.googleusercontent.com`: `same_site()`); its `error` (the quota page) or a 401/403/404/410
    → `Refused`. Anything but a 206 with `Content-Range` → `None`.
  - **Pieces** of `PIECE` (2 MB); the probe is piece 0. `connections` threads (default 4, max 16) each take the next missing
    piece, so all stay busy to the end (simpler than mdm's split-the-largest planner; with small pieces the effect is the
    same). A piece must come back 206 with the exact `Content-Range`, length and validators (ETag, Last-Modified) of the probe.
  - **Retries** per request: at once, then after 1, 2, 4, 8, 16 s (`BACKOFF`); then the file fails and the other connections
    stop after their current piece.
  - **Resume**: `<part_dir>/<key>.part` (preallocated) + `<key>.json` `{version, url, total, validators, piece, done[]}`.
    A piece is recorded only after `fsync`. The next try reuses the state only if total, validators and piece size match;
    otherwise it starts over. No cookies or headers are stored.
  - **Limits**: `Limiter`, a token bucket shared by the whole sync; with a limit, pieces shrink to about one second's budget.
    Both limits come from Options (`Syncer(connections=, speed_limit=)`, KB/s); the env vars override them. Connections
    clamp to 1–16.
  - Stop is checked between pieces and in every wait. Logs `resuming at N%` and, for files ≥ 8 MB, size, time, speed and
    connections.
- `prune(part_dir)`: unfinished downloads untouched for 30 days are deleted (their posts may be gone). Run once per session.
- Syncer: `part_dir = %APPDATA%\ClassroomSync\partial`, `key` = Drive file ID, so a resume doesn't depend on names.

### 5.8 My own turned-in work (`_sync_submission`)
- **Source:** `courses.courseWork.studentSubmissions.list(courseId, courseWorkId="-", userId="me")`: **one paged call per
  course** (only if the course has assignments and `submissions` is on), matched to assignments by `courseWorkId`. Scope
  `classroom.coursework.me.readonly` already covers it, so `SCOPES` didn't change (no new sign-in).
- **What is saved:** `assignmentSubmission.attachments` of a `TURNED_IN` / `RETURNED` submission → `<assignment>\Turned in\`.
  `CREATED` / `NEW` / `RECLAIMED_BY_STUDENT` → only with `drafts`, into `Turned in\_not turned in yet\`; otherwise their files
  are listed as "(open online)" links. A submission attachment's `driveFile` is a bare `DriveFile` (materials wrap it twice)
  and its video key is **`youTubeVideo`** (materials: `youtubeVideo`); `_links()` takes both.
- **Downloads** reuse `_download` (API) and `_download_browser` (browser/chromium) with `mine=True`, `key=<itemId>:sub:<fileId>`,
  `stamp` = the submission's `updateTime`, `when` = the latest `TURNED_IN` `stateTimestamp` in `submissionHistory[].stateHistory`
  (fallback: `updateTime`), which becomes the file's mtime. URLs come from `alternateLink` exactly as for materials.
- **Names:** my files keep `driveFile.title` (the real file name: `main.cpp`, `lab3.zip`) via `_file_name()`: `sanitize()`
  only, and a name over the 80-char cap is cut **before** its extension. The downloaded extension is added only when the
  title has none or the file is a Docs export (`Report draft` → `Report draft.docx`). No filtering by type.
- **Re-sync:** browser modes re-download when the submission's `updateTime` changed (as `itemUpdateTime` for posts); API mode
  only when that **and** the Drive `modifiedTime` changed. A file whose recorded copy is in another folder (a draft now turned
  in) gets a new copy in the new folder. Old copies are **never deleted or overwritten**: before downloading,
  everything already in the destination folder goes into `self.taken`, so a resubmitted different `main.cpp` becomes
  `main (2).cpp`. `_info.md` lists only the current submission's files.
- **Failures** (404, no access) in browser modes go to `failed` / `failed_at` under the `:sub:` key, like other files, but are
  retried **only when the submission changes** (no daily retry: a missing file of mine won't come back by itself).
- **`_info.md` "## My submission":** State (Turned in / Returned / Not turned in), Turned in (local time, only while turned in),
  Late, Grade (`assignedGrade / maxPoints`), "Open my submission" (`alternateLink`), My answer (`shortAnswerSubmission` /
  `multipleChoiceSubmission`), and "Files in this submission" (local paths relative to the assignment folder, links).
- **Log:** `    ↑ my file: main.cpp` (teacher files: `    ↓ …`).

---

## 6. Hard-won lessons (read before "simplifying" anything)

### 6.1 Windowed exe has no stdout/stderr
In a PyInstaller `--windowed` build, `sys.stdout` and `sys.stderr` are `None`. The OAuth local
server (wsgiref) writes to them and crashes. `_ensure_std_streams()` points them to
`os.devnull`. Also pass `authorization_prompt_message=""`.

### 6.2 "Scope has changed" sign-in failure
Google returns `classroom.coursework.me.readonly` under its **legacy alias**
`classroom.student-submissions.me.readonly`. oauthlib treats the mismatch as an error.
The fix is `os.environ.setdefault("OAUTHLIB_RELAX_TOKEN_SCOPE", "1")` at the top of
`classroom_core.py`. **Do not remove it.**

### 6.3 EWU blocks Drive for third-party apps
The real error (HTTP 403, reason `domainPolicy`) is
*"The domain administrators have disabled Drive apps."*
The Classroom API works (courses, posts, titles, links); **every Drive API call fails**,
including `about.get`. Only the Workspace admin can change this. Consequences:
- `drive_precheck()` runs before a sync and turns this into `DriveBlocked`, so the user doesn't get 62 identical errors.
- `account_email()` must **not** depend on Drive, so it uses OpenID userinfo.
- In `auto` mode the Syncer **switches to the built-in browser** (`chromium`, §5.5), or to the default browser if no Chromium-based browser exists. The GUI persists `download_method` and shows a one-time explainer.
- The first versions logged only `no access to a Drive file (403)`, which hid the cause. Always surface Google's `reason` and `message` (`http_error_info`).

### 6.4 Other 403 causes and how they're explained (`explain_drive_error`)
- `accessNotConfigured` / `SERVICE_DISABLED` / "has not been used": the Drive API isn't enabled in the Cloud project. The explanation includes the console link from the error message.
- insufficient scopes: the user unticked the Drive permission. Tell them to sign out and sign in again, ticking all boxes.
- per-file 403 on download: the teacher disabled downloading (`copyRequiresWriterPermission`).

### 6.5 Names must stay "the same as in Classroom", even on Windows
`sanitize()` replaces characters Windows forbids with **look-alike Unicode**, not `_`:
`:`→`꞉` (U+A789), `?`→`？`, `*`→`＊`, `"`→`”`, `<`→`‹`, `>`→`›`, `|`→`｜`, `\`→`⧵`, `/`→`⁄`.
It also turns control characters into spaces, collapses whitespace, strips trailing dots and spaces, and
prefixes reserved device names (`CON`, `NUL`, `COM1`…) with `_`. On Windows, components are
capped at **80 chars** (the 260-char `MAX_PATH`); elsewhere at 120. Linux mode only replaces `/`.
Windows rules also apply under WSL when the output is on `/mnt/…`.

### 6.6 Duplicate names
- Two courses with the same name: append ` - <section>`.
- Two items or files with the same target path in one run: append ` (2)`, ` (3)`… (`Syncer._unique`, tracked in `self.taken`).

### 6.7 Build pitfalls
- A running exe locks the file, and `copy … >nul` fails without an error, so the user kept running the old build. `build.bat` now runs `taskkill` first and errors loudly if the copy fails. **To check which build is running:** the new build logs `! <file name>: 403 <reason>`; the old one logged `no access to a Drive file (403)`.
- `where python` may hit the Microsoft Store stub, so the version check catches it.
- `.bat` files need CRLF.
- The exe is unsigned, so SmartScreen warns: More info → Run anyway.

### 6.8 Process notes
- In the original cloud workspace, another process was concurrently writing a different (Linux) build into `~/classroom-sync/`. The Windows app was developed in `~/classroom-sync-win/` to avoid clobbering it. Don't merge the two folders blindly.
- The remote shell on the user's machine is a **Linux VM**, not Windows, so it can't build or run the exe.

### 6.9 Any Chromium via CDP, never bundled, never the user's real profile
**Rule:** the built-in mode drives **whatever Chromium-based browser is already installed** over CDP, on **our own profile
per browser**. The app never bundles or downloads a browser, never touches the user's real Edge/Chrome/Brave profile or
cookies, and only passes generic Chromium flags.
- **Why CDP + a dedicated profile, not the alternatives:**
  - **Default browser** (§5.3) works, but it opens a tab per file, steals focus, and has to guess which new file in Downloads
    belongs to which URL (other downloads, "Ask where to save", Firefox placeholders). CDP's `allowAndName` + guid removes
    all the guessing.
  - **WebView2 / CEF / pywebview**: Google blocks sign-in in embedded webviews ("This browser or app may not be secure").
  - **Playwright / Selenium**: heavy (hundreds of MB of drivers or browsers in the exe). Google often blocks sign-in in
    automation-flagged browsers too. Here the user signs in through a **plain** launch with no automation flags, and only
    later runs reuse the cookies.
  - **The user's real profile**: Chromium 136+ ignores `--remote-debugging-port` on the default user-data-dir, and
    touching their real cookies is off-limits anyway.
- **Why any Chromium and not Edge only:** the developer PC ("gajar-nouka") has a **stale `App Paths\msedge.exe`** with no Edge
  installed, but Brave is there. Users remove Edge, Linux has no Edge, and the CDP calls we use are identical in every
  Chromium. Hence the discovery order in §5.5: explicit path (env, then setting), registry App Paths (HKCU, HKLM), known
  install dirs, Linux `PATH`, macOS `/Applications`. Every candidate must exist on disk.
- **Why a profile per browser:** profile formats (and cookie encryption keys) aren't portable between browsers. Switching
  from Brave to Chrome therefore means signing in once more. `browser-profile\<name>` keeps both intact.
- **Firefox is refused**: it has no Chrome DevTools Protocol (WebDriver BiDi isn't implemented here).
- **Linux snap/flatpak caveat:** Ubuntu's `chromium` / `chromium-browser` is a **snap** (the apt package is only a wrapper
  that runs it), and Flathub builds run in a flatpak sandbox. Their confinement may refuse our `--user-data-dir` under
  `~/.config/ClassroomSync` and the staging download folder. Discovery therefore prefers non-sandboxed builds, and
  `_cdp()` logs a warning when only a sandboxed one exists. Fix: install the distro's non-snap package or Google's `.deb`/`.rpm`,
  or set `CLASSROOM_SYNC_BROWSER_PATH`. This is not verified on a real snap.
- Findings from the real browser (Brave 158, 2026-12-04):
  - Signed out, `classroom.google.com` redirects to **edu.google.com** (a marketing page), not accounts.google.com. So
    `is_signed_in()` must check "stayed on classroom.google.com".
  - A non-existent doc's export URL shows a 404 page with **no** redirect, so the Syncer checks sign-in up front instead
    of relying on download redirects.
  - `Page.navigate` answers before the new page commits (`Target.getTargetInfo` url is `""`), so wait for `Page.loadEventFired`.

### 6.10 Large Drive files: `uc` drops `confirm=t`; fetch inside the browser
- The first real sync (2026-12-04, 31 courses) ended `259 new, 9 failed`, every failure "no download arrived" after 60 s.
  Cause: `drive.google.com/uc?export=download&confirm=t&id=…` answers **303 to `drive.usercontent.google.com/download?id=…
  &export=download` without `confirm`** (checked with curl), so files too large to virus-scan stop at the "can't scan this
  file for viruses" page and no download ever starts. A longer timeout can't fix that. Fix: link to
  `drive.usercontent.google.com/download?…&confirm=t` directly, read a loaded page instead of waiting (`PAGE_STATE`), and
  follow the warning's form if it still appears.
- Files whose Classroom title is just the ID (Classroom gave no title): no access, or a Google Doc behind a bare Drive link,
  which Drive's file host refuses. The second look (`drive.google.com/open?id=`) finds the Doc's export.
- Segmented downloads need authenticated requests, and reading cookies out of the profile is **off-limits** (the user's
  rule, §5.5). So the requests run as `fetch()` **inside** the browser, same-origin, from a tab parked on
  `<origin>/robots.txt` (it answers 200 without a redirect; the site root is a 404). Trade-off: Chromium multiplexes them over
  one HTTP/2 connection, so "connections" are parallel requests. That helps when the server limits each request, not when
  the line itself is full. Real separate TCP connections would need the cookies in Python: **ask the user** before that.
- mdm's engine is GPL-3.0: ideas only, never translated code.

### 6.11 One Drive file in two posts: manifest keys must include the post
- Bug (found 2026-12, MKT 7101): posts "Chapter-2" and "Chapter-2 (2)" both attach `chapter 2.pptx` (the **same Drive file
  ID**). The manifest was keyed by file ID alone, so both posts shared one entry: each post saw the other's `itemUpdateTime`,
  re-downloaded the file into the *other* post's path, and this repeated on **every** sync (one post's folder never got a copy).
- Fix: keys `<itemId>:<fileId>` (materials) and `<itemId>:sub:<fileId>` (my submissions), with the one-time migration in §5.4.
  A file that is both a material and my submission is three separate files when it's in two posts plus my work.
- Rule: anything that identifies a **local copy** (manifest keys, `failed`, prefetch results) must include the post. Only the
  `partial\` resume key stays per Drive file.

---

## 7. Testing

`python -m unittest discover -s tests -v` (≈15 s; a GUI window flashes up during `GuiTest`). Everything uses **fakes**, never real Google:
- `tests/test_cdp_browser.py`:
  - `CDPSession` against **`FakeCDP`**, a tiny threaded websocket server started by a fake `subprocess.Popen` that also writes
    `DevToolsActivePort`. Covers:
    - download completes: no Origin header, UA without "Headless", tab closed, `Browser.close`, staging wiped
    - only generic Chromium flags
    - default profile per browser
    - never begins → `None`
    - accounts.google.com redirect → `NotSignedIn` (fast)
    - `is_signed_in` both ways
    - Stop → `cancelDownload` + `SyncCancelled`
    - 8 parallel downloads matched by `frameId`
    - an exception inside the session still closes it
    - no browser → `NoBrowser`
    - profile in use (Windows)
    - error pages (quota, 404) → `Refused` fast; the virus-scan form is followed to the download
    - `fetch()` runs in one tab parked on the file's site (`robots.txt`), driven by `download_engine` end to end
  - **`DiscoveryTest`** fakes the OS (`PLATFORM`, `_exists`, `_app_paths`, `shutil.which`). Covers:
    - Windows: Edge missing (stale registry) but Brave present → Brave; registry beats dirs; Edge > Chrome > Brave;
      per-user Chromium/Vivaldi; nothing → `NoBrowser` with the winget hints
    - env vs setting vs missing path; Firefox refused
    - Linux: chromium on `PATH`; snap only used as a last resort and flagged by `sandboxed()`; distro hints
    - macOS `/Applications`; `sandboxed()` on real wrapper scripts; `browser_name()`
  - `RealBrowserTest` (opt-in) runs the installed browser headless on a throwaway profile against a local HTTP server: a
    download, a page with no download, Drive-like quota and 404 pages (→ `Refused`), the virus-scan form, and
    `download_engine` over the real in-page `fetch()` (5 MB in 2 MB pieces, after the warning page).
- `tests/test_download_engine.py`: `FakeServer` (ranges over in-memory bytes). Covers: each piece fetched once over several
  connections; resume after Stop without refetching finished pieces; a changed file (new ETag) starts over; retries; giving
  up keeps finished pieces; Drive pages (form followed; quota/403 → `Refused`; a link off Google, a 200 or no answer →
  `None`); the speed limit; Stop during a limit wait; Content-Disposition names; `prune`.
- `tests/test_sync.py`: API, browser and chromium modes, the `edge` alias, `browser_path` + snap warning in the log, fallback
  order (`NoBrowser` → default browser), env vars, settings migration (`browser_mode`, `edge` → `chromium`), and a GUI run.
  Also: a failed file is skipped for a day, then retried; failures from older builds are retried; Google's reason is logged.
  **`SubmissionTest`** (§5.8): `fake_classroom()`'s `courseWork().studentSubmissions().list` is `list_submissions`, paged
  over `SUB_PAGES` (empty by default, so the other tests see no submissions) and logged in `SUB_CALLS`; a test swaps the
  data with `mock.patch.dict(globals(), MATERIALS=…, WORK=…, SUB_PAGES=…)`. Covers, in API and chromium mode: TURNED_IN with
  `main.cpp` + `lab3.zip` + a Google Doc + a link, RETURNED with a grade and a short answer, CREATED skipped, two pages;
  original names kept, Doc → `.docx`, mtime = latest turn-in; the same file ID in two posts and my submission → three files,
  and a second sync downloads 0. Also: drafts, then turned in (new copy, draft kept); `submissions=False` → no folders and no
  API call; env overrides; resubmitted with another `main.cpp` → `main (2).cpp`, old kept; a missing own file is not retried
  a day later, only when the submission changes; old fileId-only manifests → no downloads; an old duplicate entry goes to
  the post whose folder holds the file. `GuiTest` checks the submission settings reach the Syncer.
  The GUI run covers: "Using Brave"; Connections/Speed limit clamped, saved and passed to the Syncer; ✗/✓ sign-in state, remembered across restarts; auto → chromium switch; the
  not-signed-in prompt; the sign-in button; "Choose browser…" refusing Firefox; combobox persistence; sign-out deleting
  the profiles. `FakeSession` replaces `cdp_browser.CDPSession`.
- One unexplained single `ERROR` showed up in ~20 full runs on 2026-12-04 and couldn't be reproduced. If it recurs,
  capture the traceback.

The older notes below describe the same fakes (they were ad-hoc scripts before `tests/` existed):
- **Engine (API mode):** fake `classroom` and `drive` objects (`SimpleNamespace` + `Req.execute()`), with `core.MediaIoBaseDownload` monkey-patched to write bytes directly. Checks: folder layout, date sorting, the second run reporting `unchanged`, and Windows-safe names.
- **Error mapping:** construct `googleapiclient.errors.HttpError(resp, json_body)` with the real error bodies (`accessNotConfigured`, `insufficientPermissions`, `domainPolicy`) and assert on `explain_drive_error`, `drive_precheck`, and `DriveBlocked`.
- **Browser mode:** monkey-patch `core.webbrowser.open` with a fake that behaves like Chromium (writes `Unconfirmed N.crdownload`, then renames it to the final name after 1 s; a `locked` ID never produces a file). Use a short `BrowserDownloader` start timeout. Verified:
  - auto-switch on `domainPolicy`,
  - correct export URLs with `authuser`,
  - files renamed to Classroom titles and moved,
  - unrelated Downloads files left alone,
  - Forms and locked files kept as links,
  - second run opens **0** tabs.
- **GUI:** run `app.App()` under `xvfb-run` with `core.get_credentials`, `build_services`, `account_email(*a)` and `list_courses` stubbed. Drive it with `after()` (untick a course, `start_sync`) and screenshot with ImageMagick `import -window root`. Stub `app.messagebox.showinfo` so modals don't block.
- `oauthlib` scope alias: call `parse_token_response()` with the aliased scope and assert it fails without `OAUTHLIB_RELAX_TOKEN_SCOPE` and passes with it.

When changing either `account_email`'s signature or `Syncer`'s constructor, update the test stubs.

---

## 8. Current status (2026-12-04)

| Piece | Status |
|---|---|
| Build via `build.bat` on the user's PC (device "gajar-nouka", Desktop at `O:\Desktop`) | ✅ works |
| Google sign-in with the EWU account | ✅ works (after the scope-alias fix) |
| Classroom listing (12 courses, materials, assignments, `_info.md`, folder tree) | ✅ works on real data |
| Drive API downloads | ❌ blocked by the EWU admin (`domainPolicy`), so API mode is not usable for this account |
| Browser mode (default browser) | ✅ passes simulated tests; ⏳ not verified on the real machine. Now only a last resort. |
| Built-in browser mode (`chromium`) | ✅ first real sync with the EWU account (2026-12-04): 259 new, 9 failed (§6.10, fixed since); ✅ fake-CDP, fake-OS discovery, engine + GUI tests; ✅ real headless **Brave 158** against a local server; ⏳ Linux snap/flatpak and macOS untested |
| Download engine (§5.7) | ✅ fake and real-browser (local server) tests; ⏳ **not yet run against real Drive** (206 answers to the in-page fetch, the 9 retried files) |
| My turned-in work (§5.8) + per-post manifest keys (§6.11), 2026-12-05 | ✅ fake API/chromium + GUI tests on Windows 10; ⏳ **not yet run against the real EWU account** (real `studentSubmissions` shape, downloading my own files through the built-in browser, migration of the real manifest) |

### Things to verify on the real machine (built-in browser mode)
- Edge is **not** actually installed on "gajar-nouka" (stale registry entry). `find_browser()` picks **Brave** ("Using Brave").
- Sign-in window → Google sign-in with the EWU account works on the dedicated profile, then ✓ appears.
- `drive.usercontent.google.com/download` answers the in-page `fetch()` with 206 pieces (the log shows `✓ … MB in … s` for big files).
- The 9 files that failed on 2026-12-04 are tried again: they download, or log `Google refused: <reason>`.
- Stop during a big download, then Sync again: the log says `resuming at N%`.
- Re-sync starts no browser; Stop mid-download leaves no browser process.

### Things to verify on the real machine (my turned-in work)
- First sync after the update: the log has `↑ my file: …` lines, and the Done line `(N of them my turned-in files)`.
- Already-synced teacher files are **not** downloaded again (manifest migration), and MKT 7101's "Chapter-2 (2)" gets its own
  `chapter 2.pptx` once; the sync after that downloads 0 files.
- My files open (a `.cpp` is code, not an HTML error page) and keep their real names.

### Things to verify on the real machine (default-browser mode)
- Brave auto-closes download-only tabs, and the first sync (~60 files) doesn't trigger the "Allow multiple downloads?" prompt, or the user allows it.
- `authuser=<email>` is honored by `drive.usercontent.google.com/download` and the `docs.google.com/*/export` URLs.
- Brave's "Ask where to save each file" is OFF and its download folder matches `downloads_dir()`.
- Any 403 or HTML error pages that get *downloaded* as files (would be misfiled). Not yet guarded against.

### Known limitations and ideas (not done)
- Browser mode can't download **Drive folders** attached to posts; they're kept as links. A possible approach is opening the folder for the user to "Download all".
- Default-browser mode steals focus each time a tab opens (the built-in browser mode doesn't).
- If the app is killed hard (Task Manager), the `atexit` hook doesn't run and the headless browser may survive. A Windows
  Job Object (`KILL_ON_JOB_CLOSE`) would fix it. Not done.
- The built-in browser mode, like browser mode, can't download attached **Drive folders** (kept as links).
- No tray icon or background scheduler beyond the Windows Run key, and no Task Scheduler option.
- No code signing, so SmartScreen warns on first launch.
- My own submissions are downloaded (§5.8), but API mode doesn't remember failed ones (as for materials), and a Drive
  **folder** I submitted is a link in browser modes.
- Course or item deletions in Classroom aren't propagated (local copies are kept on purpose).
- The engine's connections share one HTTP/2 connection (§6.10).
- Playwright with a persistent profile: rejected (§6.9). The CDP-over-a-dedicated-profile approach replaced it.

---

## 9. Conventions for future changes
- Keep the engine GUI-agnostic. Talk to the UI only through the `log`, `progress`, `stop_event` and `on_mode_switch(mode)` callbacks.
- `classroom_core` imports `cdp_browser` **lazily** (inside methods), because `cdp_browser` imports `classroom_core`.
- The CDP port must stay localhost-only, Origin-less, and must die with the sync. Never point `CDPSession` at a user's real profile, never bundle or download a browser, and keep launch flags generic (no vendor-specific ones).
- Never touch Tk from the worker thread. Post to the queue instead.
- Anything the user must fix → raise `SetupError` with a plain-English, actionable message.
- Preserve the manifest format, or migrate it. Users already have synced folders.
- If you change `SCOPES`, bump the token filename.
- Keep `build.bat` and `README.md` in CRLF.
- Respond to the user in **English**. They write in Banglish, iterate quickly, and send screenshots or logs from the real app as feedback.
