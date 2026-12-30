# Classroom Sync for Windows

A desktop app that copies your Google Classroom courses to a folder on your Desktop, so you can open them offline.

```
Desktop\Classroom\
└── CSE 246꞉ Algorithms\            ← same name as the course
    ├── Materials\
    │   ├── 2026-09-01 Lecture 1\    ← date + same title → sorted by date
    │   │   ├── _info.md             ← description, YouTube/Form/web links
    │   │   └── Slides.pptx
    │   └── 2026-09-10 Lecture 2\ …
    └── Assignments\
        └── 2026-09-05 Lab 1\        ← _info.md also shows the due date
            └── Turned in\           ← your own submitted files, with their real names
```

> **Download:** get `ClassroomSync-Setup.exe` from [Releases](https://github.com/noobotos1690/ClassroomSync/releases/latest), run it, then follow *First launch* below. Version 2 is rewritten in Rust (smaller, less memory) and keeps your files and settings from the Python version, which is still in `legacy-python\`. To build version 2 yourself, install Rust and double-click **`build.bat`** in this folder; see *Rust version (developers)* at the end.

## Build the old Python version (optional)

1. Unzip this folder anywhere.
2. Double-click **`legacy-python\build.bat`**. It sets up a private build environment, packages the app, and copies **`ClassroomSync.exe` to your Desktop**. This takes 2–4 minutes.
   - If it says Python is missing, run `winget install Python.Python.3.12` in a terminal and then run `build.bat` again.
3. If SmartScreen warns you on the first launch, click **More info → Run anyway**. Unsigned home-made apps always get this warning.

## First launch (once)

Google requires you to have your own OAuth client before any app can read Classroom. The app walks you through it:

1. Go to [Google Cloud Console](https://console.cloud.google.com/), create a project, and enable the **Google Classroom API** and the **Google Drive API**.
2. On the **OAuth consent screen**, choose **External** and add your Classroom e-mail under **Test users**.
3. Under **Credentials → OAuth client ID**, choose **Desktop app** and download the JSON file.
4. In the app, click **Choose credentials.json…**, then sign in with Google in the browser tab that opens.
5. **University accounts (EWU):** click **Sign in to Google for downloads…** under Options. A separate browser window opens: sign in with your university account there within 3 minutes, then **close that window**. A green **✓ signed in** appears. You only do this once (see below).

**Tip:** if you put `credentials.json` next to `legacy-python\build.bat` *before* building, it gets built into the exe and the app skips step 4's file picker. Only do that for your own copy; don't share that exe.

## Everyday use

Double-click **ClassroomSync** and press **Sync now**. Only new or changed files are downloaded.

There are also two options that make it zero-click:
- **Sync automatically when app opens** starts the sync as soon as you launch the app.
- **Sync when Windows starts** runs a sync silently at login and then closes the app.

## Your own turned-in work

**Download my turned-in work** (on by default) saves what you submitted for each assignment into a **`Turned in`** folder inside that assignment's folder. Files keep their real names (`main.cpp`, `lab3.zip`, `report.pdf`); a Google Doc you attached becomes `.docx` (or `.pdf`, as set under Options). Each file's date is the time you turned it in. The assignment's `_info.md` gets a **My submission** section: turned in or returned, when, late or not, your grade, your short answer, and the files and links of your current submission.
- **Also save attached but not turned in** also saves files you attached but haven't turned in yet, into `Turned in\_not turned in yet`.
- If you take a submission back and turn in different files, the old copies stay on disk; `_info.md` lists which files are in the current submission.

## University accounts: built-in browser

Some universities, EWU included, block third-party apps from reading Google Drive. The app notices this and switches to **Built-in browser** by itself (Options → **Download method**):

- It uses a browser you already have: **Edge, Chrome, Brave, Chromium or Vivaldi** (Firefox can't be used). Options shows which one, e.g. **Using Brave**. **Choose browser…** picks a different one.
- It keeps **its own** profile in that browser, separate from your normal browsing. You sign in to Google in it **once** with **Sign in to Google for downloads…**: a window opens, you sign in with your university account and close the window. Then **✓ signed in** appears. The app never sees your password.
- During a sync that browser runs **hidden**: no tabs, nothing steals focus, and nothing goes through your Downloads folder. Each file goes straight into its course folder, named after its Classroom title.
- Big Drive files download in pieces over several connections at once (4 by default). If a sync stops halfway (Stop, a crash, the network drops), the next sync **continues where it left off** ("resuming at 40%") instead of starting over.
- If you switch to a different browser, sign in once more: each browser has its own profile.
- If the sign-in expires, the sync stops and the app offers to open the sign-in window again.
- If you have no such browser, install one (`winget install Google.Chrome` or `winget install Hibbiki.Chromium`). The app never downloads a browser by itself.

Files the teacher made download-protected can't be downloaded. They're saved as links in `_info.md`. The log shows Google's reason (`Google refused: …`). A file that didn't download is tried again a day later, or sooner if the teacher edits that post.

Options → **Connections** (1–16, default 4) sets how many parts of a file download at once. More can be faster when Google slows each part down, but not when your internet line is already full. **Speed limit** caps the whole sync in KB/s, so the app doesn't use all your bandwidth; **0** means no limit.

Advanced (environment variables, see `.env.example`): `CLASSROOM_SYNC_CONNECTIONS` and `CLASSROOM_SYNC_SPEED_LIMIT` override those two options; `CLASSROOM_SYNC_BROWSER_TIMEOUT` is the seconds to wait for a download to start (default 180).

**Download method** choices:
- **Automatic** (default): Google API, falling back to Built-in browser when your university blocks it.
- **Google API**: never falls back.
- **Built-in browser**: recommended for university accounts.
- **Default browser (old)**: opens a download tab per file in your normal browser and picks the files up from Downloads. For this, keep that browser signed in, turn **off** "Ask where to save each file", set **Browser downloads folder…** if it saves elsewhere, and don't download other things while it syncs.

If you used the old "Download through my web browser" option, the app keeps you on **Default browser (old)**. Switch to **Built-in browser** and sign in once.

## Troubleshooting

| Problem | Fix |
|---|---|
| Google says **"Access blocked / admin_policy_enforced"** | Your university's Google admin blocks third-party apps. Only IT can allow it. |
| You have to sign in again every 7 days | In the Cloud Console, set the OAuth consent screen's **Publishing status** to **In production**. |
| `download disabled by the teacher` | The teacher turned off downloads. The link to the file is in `_info.md`. |
| `Google refused: Too many users have viewed or downloaded this file recently` | Google's limit for popular files. Nothing to do: the app tries again a day later. |
| `… (continues next sync)` | The network dropped during a download. The next sync continues it. |
| "No Chromium-based browser was found" | Install Chrome or Chromium (see above), or point the app to one with **Choose browser…**. |
| "The built-in browser isn't signed in" | Click **Sign in to Google for downloads…**, sign in with your Classroom account, close that window, and sync again. |
| "Browser profile in use" | Close the browser window Classroom Sync opened (all of its tabs) and try again. |
| "Sign-in timed out" | Sign-in waits 3 minutes. Start it again, or press **Cancel** to stop waiting. |
| "Google blocked this account for this app" | A school admin setting. Only your university's IT can allow it. |
| "No internet, or Google can't be reached" | Check your connection and sync again. It continues where it left off. |
| Something else is stuck | Press **Stop** (or **Cancel**), then press **Copy** next to the log, or look at the end of `%APPDATA%\ClassroomSync\sync.log`: each step is written there with its time, never a password or token. |
| The build failed | Send the contents of `build.log` to Claude. |

The app keeps its settings, sign-in and its own browser profile (`browser-profile`) in `%APPDATA%\ClassroomSync`, and unfinished downloads in `partial` (deleted after 30 days if never finished). Delete that folder to reset it. **Sign out** also offers to delete the browser profile.

## Rust version (developers)

Needs Rust (`winget install Rustlang.Rustup`). From this folder:

```
cargo test --workspace                                   # all tests, fakes only, no Google
cargo build -p classroom-sync-cli --release              # target\release\classroom-sync.exe
cargo build -p classroom-sync-app --release              # target\release\ClassroomSync.exe (the window)
target\release\classroom-sync.exe --help                # same flags as the Python CLI
```

The command-line version uses the same settings folder, sign-in, built-in browser profile and `Classroom` folder as the app. The first run moves your sign-in into Windows Credential Manager, so you don't sign in again. For a university account, sign in to Google for downloads once in the Python app first. Add `--dry-run` to see what it would download without changing anything. The Rust app (`ClassroomSync.exe`, Phase 3) uses the same files too, and adds a **Theme** option (System, Light, Dark) and a log file, `%APPDATA%\ClassroomSync\sync.log`. Only one copy runs at a time: starting it again brings the open window to the front. `build.bat` (this folder) builds it, copies it to the Desktop and, if Inno Setup 6 is installed (`winget install JRSoftware.InnoSetup`), makes `dist\ClassroomSync-Setup.exe`. The installer needs no admin rights, adds a Start menu entry and an uninstaller, and uninstalling never removes your settings, sign-in or `Classroom` folder. A `credentials.json` next to `build.bat` gets built into both: keep those files to yourself.
