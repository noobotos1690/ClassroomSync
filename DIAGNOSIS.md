# Diagnosis: sign-in "doesn't complete" and the window freezes

Line numbers are for commit `54fb7c6` (before the fix). Evidence: `sync.log` of 2026-12-29, the browser
profile's timestamps, and a reproduction on a scratch `%APPDATA%` with a harmless fake browser.

## Top cause

1. Message boxes were opened on the UI thread, with no owner window (`app/src/main.rs:101`, `rfd` → `MessageBoxW(NULL, …)`).
2. While such a box waits, the window can't handle a click, and the box can sit **behind** the window or Chrome. It looks frozen.
3. Sync shows one as soon as it switches to the built-in browser (`main.rs:482`); sign-in shows one behind the Chrome window it just opened (`main.rs:377`).
4. The sign-in had worked. Pressing OK too early, or killing the app, made it look failed.
5. Neither sign-in had a Cancel, and several waits ignored Stop.

**Reproduced:** click "Sign in to Google for downloads…" → a `#32770` message box with owner 0 opens → raise the
main window over it → the main window ignores even a close request.

**In the log:** 18:56:34 "Your university blocks Drive for apps → downloading through the built-in browser
instead." (written only *after* the browser was confirmed signed in, `sync.rs:418-420`), then nothing, and a new
start at 18:57:58. That line and the message box come from the same step.

## The path

| Step | Where | Thread |
|---|---|---|
| App start → `connect()` | `main.rs:246` | UI, work in `run_bg` |
| OAuth: loopback server, system browser, wait | `auth.rs:286-328` | worker |
| Token saved to Credential Manager (fallback `token-rs.json`) | `auth.rs:109`, `:259` | worker |
| "Sign in to Google for downloads…" | `main.rs:366` | **UI: launch, then a blocking message box** |
| Sync now → `Syncer::run` | `main.rs:264`, `:306` | worker |
| First API call: `drive_precheck` | `sync.rs:393`, `google.rs` `get()` | worker |
| Drive blocked → hidden browser → signed in? | `sync.rs:409-420`, `:424` | worker |
| `Msg::ModeSwitched` → `info(…)` | `main.rs:476-487` | **UI: blocking message box** |

## The checklist

| | Finding | Where | Verdict |
|---|---|---|---|
| a | `info/warn/error/ask` block the UI thread; so do the file pickers (no owner). Deleting the browser profiles on sign-out also ran there | `main.rs:100-114`, `:326`, `:393`, `:554`, `:358` | **Main cause** |
| b | Loopback server: random free port, state checked, ends by itself, but only after 5 min and with no Cancel. Google's "Access blocked" page never redirects, so that case always waited the full 5 min | `auth.rs:32`, `:287`, `:306-312` | Contributes |
| c | Saved and read through the same `TokenStore`; `scope` is ignored, so aliases can't fail it | `auth.rs:96-120`, `:186` | Not a cause |
| d | The sign-in window was launched and forgotten: no pid, never closed. Pressing OK before closing it → "still open" (log, 18:50:33). DevTools wait is 30 s, but `resolve`/`is_signed_in` ignore Stop for up to 60 s more (Stop took 20 s at 18:58:07). NotSignedIn asks once, it doesn't loop | `cdp/src/lib.rs:215-226`, `session.rs:234`, `:405-416`, `:528` | Contributes |
| e | Named mutex, freed by Windows when the process dies. Can't go stale | `win.rs` `single_instance` | Not a cause |
| f | No limit on reading an answer's body, so a stalled connection waits forever; nothing is retried after a network error; Stop isn't seen during a call | `google.rs` `agent()`, `get()`, `download_once()` | Contributes |
| g | `admin_policy_enforced` in a redirect gave a message. A refused *refresh* opened the browser again, and a 403 on the course list only reached the log | `auth.rs:242`, `:319`; `main.rs:518` | Contributes |

Also: the window's close button didn't stop the worker, and a cancelled or failed sign-in left "Sync now"
enabled with no account behind it.

The signed-in browser profile is gone from this PC: `browser-profile` was created again at 18:59:14, between
"Stopped" (18:58:27) and the next sync. The only code that removes it is Sign out → "Also remove the Google
sign-in of the built-in browser" (`main.rs:357`). So one new browser sign-in is needed.

Why Chrome and not Brave, which was signed in before: browsers are tried in the order Edge, Chrome, Brave
(`cdp/src/lib.rs:20`). Edge isn't installed here, and Chrome arrived on 2026-12-23, so the app moved to Chrome and its
empty profile. "Choose browser…" pins one.
