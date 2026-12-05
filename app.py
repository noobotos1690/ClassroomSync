"""
Classroom Sync — one-click offline copy of your Google Classroom.

Run:  python app.py          (normal window)
      python app.py --auto   (sync immediately, then close — used by "Sync when Windows starts")
"""

from __future__ import annotations

import json
import os
import queue
import shutil
import subprocess
import sys
import threading
import tkinter as tk
import webbrowser
from pathlib import Path
from tkinter import filedialog, messagebox, ttk
from tkinter.scrolledtext import ScrolledText

import classroom_core as core
import cdp_browser

try:
    import sv_ttk  # Windows 11 style theme
except ImportError:
    sv_ttk = None

APP_TITLE = "Classroom Sync"
CONSOLE_URL = "https://console.cloud.google.com/apis/credentials"
AUTO = "--auto" in sys.argv
METHODS = {  # Settings "download_method" → combobox label
    "auto": "Automatic",
    "api": "Google API",
    "chromium": "Built-in browser (recommended for university accounts)",
    "browser": "Default browser (old)",
}


# ───────────────────────── settings ─────────────────────────

class Settings:
    DEFAULTS = {
        "output": str(core.default_output_dir()),
        "export": "office",
        "announcements": False,
        "include_archived": False,
        "date_prefix": True,
        "sync_on_open": False,
        "download_method": "auto",  # auto | api | chromium | browser (see METHODS)
        "browser_path": "",         # chromium mode: chosen browser exe, "" = auto-detect
        "signed_in_browser": "",    # browser name whose profile was last seen signed in
        "connections": 4,           # chromium mode: parallel requests per Drive file, 1-16
        "speed_limit": 0,           # chromium mode: KB/s for the whole sync, 0 = no limit
        "include_submissions": True,  # my own turned-in work → "Turned in/" in each assignment
        "include_drafts": False,      # …and attached-but-not-turned-in files → "Turned in/_not turned in yet/"
        "downloads_dir": "",      # "" = auto-detect
        "excluded_courses": [],   # unticked course ids → new courses are ticked by default
    }

    def __init__(self):
        self.path = core.config_dir() / "settings.json"
        self.data = dict(self.DEFAULTS)
        try:
            saved = json.loads(self.path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            saved = {}
        self.data.update(saved)
        if "download_method" not in saved and saved.get("browser_mode"):
            self.data["download_method"] = "browser"  # the old "Download through my web browser" box
        m = self.data["download_method"]
        self.data["download_method"] = core.MODE_ALIASES.get(m, m)  # "edge" → "chromium"

    def __getitem__(self, k):
        return self.data[k]

    def set(self, k, v):
        self.data[k] = v
        self.path.write_text(json.dumps(self.data, indent=2), encoding="utf-8")


# ───────────────────────── autostart (Windows) ─────────────────────────

RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"


def autostart_command() -> str:
    if getattr(sys, "frozen", False):
        return f'"{sys.executable}" --auto'
    pyw = Path(sys.executable).with_name("pythonw.exe")
    return f'"{pyw if pyw.exists() else sys.executable}" "{Path(__file__).resolve()}" --auto'


def autostart_enabled() -> bool:
    if not core.IS_WINDOWS:
        return False
    import winreg
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY) as k:
            winreg.QueryValueEx(k, core.APP_NAME)
            return True
    except OSError:
        return False


def set_autostart(on: bool) -> None:
    if not core.IS_WINDOWS:
        return
    import winreg
    with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY, 0, winreg.KEY_SET_VALUE) as k:
        if on:
            winreg.SetValueEx(k, core.APP_NAME, 0, winreg.REG_SZ, autostart_command())
        else:
            try:
                winreg.DeleteValue(k, core.APP_NAME)
            except OSError:
                pass


def open_path(p: Path) -> None:
    p.mkdir(parents=True, exist_ok=True)
    if core.IS_WINDOWS:
        os.startfile(p)  # type: ignore[attr-defined]
    elif sys.platform == "darwin":
        subprocess.Popen(["open", str(p)])
    else:
        subprocess.Popen(["xdg-open", str(p)])


# ───────────────────────── app ─────────────────────────

class App(tk.Tk):
    def __init__(self):
        super().__init__()
        self.title(APP_TITLE)
        self.geometry(f"920x{min(830, self.winfo_screenheight() - 80)}")  # room for the log, never off-screen
        self.minsize(740, 600)
        try:
            self.iconbitmap(default=str(core.resource_path("app.ico")))
        except tk.TclError:
            pass
        if sv_ttk:
            sv_ttk.set_theme("light")
        self.accent = "Accent.TButton" if sv_ttk else "TButton"

        self.settings = Settings()
        self.q: queue.Queue = queue.Queue()
        self.stop_event = threading.Event()
        self.worker: threading.Thread | None = None
        self.classroom = self.drive = None
        self.courses: list[dict] = []
        self.course_vars: dict[str, tk.BooleanVar] = {}

        font = "Segoe UI" if core.IS_WINDOWS else "TkDefaultFont"
        s = ttk.Style(self)
        s.configure("Title.TLabel", font=(font, 18, "bold"))
        s.configure("Sub.TLabel", font=(font, 10), foreground="#6b6b6b")

        self.container = ttk.Frame(self)
        self.container.pack(fill="both", expand=True)
        self.after(100, self._poll)

        if core.client_secrets_path():
            self.show_main()
            self.connect()
        else:
            self.show_setup()

    def _clear(self):
        for w in self.container.winfo_children():
            w.destroy()

    # ── first-run setup screen ────────────────────────────────────────
    def show_setup(self):
        self._clear()
        f = ttk.Frame(self.container, padding=36)
        f.pack(fill="both", expand=True)
        ttk.Label(f, text="Welcome to Classroom Sync", style="Title.TLabel").pack(anchor="w")
        ttk.Label(f, text="One-time setup (≈5 min). Google requires your own OAuth client file "
                          "(credentials.json) before any app can read your Classroom.",
                  style="Sub.TLabel", wraplength=780, justify="left").pack(anchor="w", pady=(4, 22))
        for s in (
            "1.   Open Google Cloud Console and create a project (any name).",
            "2.   APIs & Services → Library → enable “Google Classroom API” and “Google Drive API”.",
            "3.   OAuth consent screen → External → under Test users, add your Classroom e-mail.",
            "4.   Credentials → Create credentials → OAuth client ID → Application type “Desktop app”.",
            "5.   Download the JSON file, then click “Choose credentials.json” below.",
        ):
            ttk.Label(f, text=s, wraplength=780, justify="left").pack(anchor="w", pady=4)
        row = ttk.Frame(f)
        row.pack(anchor="w", pady=28)
        ttk.Button(row, text="Open Google Cloud Console",
                   command=lambda: webbrowser.open(CONSOLE_URL)).pack(side="left")
        ttk.Button(row, text="Choose credentials.json…", style=self.accent,
                   command=self.choose_secrets).pack(side="left", padx=12)

    def choose_secrets(self):
        p = filedialog.askopenfilename(title="Select the downloaded OAuth client JSON",
                                       filetypes=[("JSON", "*.json"), ("All files", "*.*")])
        if not p:
            return
        try:
            data = json.loads(Path(p).read_text(encoding="utf-8"))
            if "installed" not in data:
                raise ValueError("This isn't a “Desktop app” OAuth client. "
                                 "Create one with Application type = Desktop app.")
        except (OSError, ValueError) as e:
            messagebox.showerror(APP_TITLE, f"That file doesn't look right:\n\n{e}")
            return
        shutil.copyfile(p, core.config_dir() / "credentials.json")
        self.show_main()
        self.connect()

    # ── main screen ───────────────────────────────────────────────────
    def show_main(self):
        self._clear()
        root = ttk.Frame(self.container, padding=(22, 16))
        root.pack(fill="both", expand=True)
        root.columnconfigure((0, 1), weight=1, uniform="cols")  # equal halves: the method label fits
        root.rowconfigure(2, weight=1)
        root.rowconfigure(5, weight=1)

        head = ttk.Frame(root)
        head.grid(row=0, column=0, columnspan=2, sticky="ew")
        ttk.Label(head, text=APP_TITLE, style="Title.TLabel").pack(side="left")
        ttk.Button(head, text="Sign out", command=self.sign_out).pack(side="right")
        self.account_lbl = ttk.Label(head, text="Connecting…", style="Sub.TLabel")
        self.account_lbl.pack(side="right", padx=10)

        out = ttk.Frame(root)
        out.grid(row=1, column=0, columnspan=2, sticky="ew", pady=(14, 12))
        ttk.Label(out, text="Save to").pack(side="left")
        self.out_var = tk.StringVar(value=self.settings["output"])
        ent = ttk.Entry(out, textvariable=self.out_var)
        ent.pack(side="left", fill="x", expand=True, padx=8)
        ent.bind("<FocusOut>", lambda _e: self._save_out())
        ttk.Button(out, text="Browse…", command=self.browse).pack(side="left")
        ttk.Button(out, text="Open folder",
                   command=lambda: open_path(Path(self.out_var.get()))).pack(side="left", padx=(6, 0))

        # courses (scrollable checklist)
        cbox = ttk.LabelFrame(root, text=" Courses ", padding=10)
        cbox.grid(row=2, column=0, sticky="nsew", padx=(0, 12))
        top = ttk.Frame(cbox)
        top.pack(fill="x")
        ttk.Button(top, text="All", width=6, command=lambda: self._tick_all(True)).pack(side="left")
        ttk.Button(top, text="None", width=6, command=lambda: self._tick_all(False)).pack(side="left", padx=6)
        ttk.Button(top, text="Refresh", command=self.connect).pack(side="right")
        holder = ttk.Frame(cbox)
        holder.pack(fill="both", expand=True, pady=(8, 0))
        self.canvas = tk.Canvas(holder, highlightthickness=0, bd=0, height=160)
        sb = ttk.Scrollbar(holder, orient="vertical", command=self.canvas.yview)
        self.course_frame = ttk.Frame(self.canvas)
        self.course_frame.bind("<Configure>",
                               lambda _e: self.canvas.configure(scrollregion=self.canvas.bbox("all")))
        win = self.canvas.create_window((0, 0), window=self.course_frame, anchor="nw")
        self.canvas.bind("<Configure>", lambda e: self.canvas.itemconfigure(win, width=e.width))
        self.canvas.configure(yscrollcommand=sb.set)
        self.canvas.pack(side="left", fill="both", expand=True)
        sb.pack(side="right", fill="y")
        self.canvas.bind("<Enter>", lambda _e: self.canvas.bind_all(
            "<MouseWheel>", lambda e: self.canvas.yview_scroll(-int(e.delta / 120), "units")))
        self.canvas.bind("<Leave>", lambda _e: self.canvas.unbind_all("<MouseWheel>"))
        ttk.Label(self.course_frame, text="Loading courses…", style="Sub.TLabel").pack(anchor="w")

        # options
        obox = ttk.LabelFrame(root, text=" Options ", padding=12)
        obox.grid(row=2, column=1, sticky="nsew")
        ttk.Label(obox, text="Google Docs / Slides / Sheets as").pack(anchor="w")
        labels = {"office": "Word / PowerPoint / Excel", "pdf": "PDF"}
        self.export_var = tk.StringVar(value=labels[self.settings["export"]])
        cb = ttk.Combobox(obox, textvariable=self.export_var, state="readonly", values=list(labels.values()))
        cb.pack(fill="x", pady=(4, 12))
        cb.bind("<<ComboboxSelected>>", lambda _e: self.settings.set(
            "export", "pdf" if self.export_var.get() == "PDF" else "office"))
        ttk.Label(obox, text="Download method").pack(anchor="w")
        self.method_var = tk.StringVar(value=METHODS.get(self.settings["download_method"], METHODS["auto"]))
        mb = ttk.Combobox(obox, textvariable=self.method_var, state="readonly", values=list(METHODS.values()))
        mb.pack(fill="x", pady=(4, 6))
        mb.bind("<<ComboboxSelected>>", lambda _e: self.settings.set(
            "download_method", next(k for k, v in METHODS.items() if v == self.method_var.get())))
        srow = ttk.Frame(obox)
        srow.pack(fill="x", pady=(0, 10))
        ttk.Button(srow, text="Sign in to Google for downloads…", command=self.browser_sign_in).pack(side="left")
        self.signin_lbl = ttk.Label(srow, text="")
        self.signin_lbl.pack(side="left", padx=8)
        brow = ttk.Frame(obox)
        brow.pack(fill="x", pady=(0, 10))
        ttk.Button(brow, text="Choose browser…", command=self.choose_browser).pack(side="left")
        self.browser_lbl = ttk.Label(brow, text="")
        self.browser_lbl.pack(side="left", padx=8)
        lrow = ttk.Frame(obox)  # download_engine limits (built-in browser)
        lrow.pack(fill="x", pady=(0, 10))
        self.conn_var = tk.StringVar(value=str(self.settings["connections"]))
        self.speed_var = tk.StringVar(value=str(self.settings["speed_limit"]))
        ttk.Label(lrow, text="Connections").pack(side="left", padx=(0, 6))
        conn = ttk.Spinbox(lrow, from_=1, to=16, width=2, textvariable=self.conn_var, command=self._save_limits)
        conn.pack(side="left")
        ttk.Label(lrow, text="Speed limit").pack(side="left", padx=(14, 6))
        speed = ttk.Entry(lrow, width=6, textvariable=self.speed_var)  # no arrows: the row must fit
        speed.pack(side="left")
        ttk.Label(lrow, text="KB/s").pack(side="left", padx=(6, 0))
        for w in (conn, speed):
            w.bind("<FocusOut>", self._save_limits)
            w.bind("<Return>", self._save_limits)
        self.opt_vars = {}
        for key, text in (("announcements", "Include announcements"),
                          ("include_archived", "Include archived courses"),
                          ("date_prefix", "Date in folder names (sorts by date)"),
                          ("sync_on_open", "Sync automatically when app opens"),
                          ("include_submissions", "Download my turned-in work"),
                          ("include_drafts", "Also save attached but not turned in")):
            v = tk.BooleanVar(value=self.settings[key])
            ttk.Checkbutton(obox, text=text, variable=v,
                            command=lambda k=key, v=v: self._opt_changed(k, v)).pack(
                anchor="w", pady=3, padx=(24 if key == "include_drafts" else 0, 0))  # under its parent box
            self.opt_vars[key] = v
        ttk.Button(obox, text="Browser downloads folder…", command=self.choose_downloads).pack(anchor="w", pady=(6, 3))
        if core.IS_WINDOWS:
            self.autostart_var = tk.BooleanVar(value=autostart_enabled())
            ttk.Checkbutton(obox, text="Sync when Windows starts", variable=self.autostart_var,
                            command=lambda: set_autostart(self.autostart_var.get())).pack(anchor="w", pady=3)
        self._refresh_browser()
        self.update_idletasks()
        root.rowconfigure(2, minsize=obox.winfo_reqheight())  # never clip Options; the log shrinks instead

        pr = ttk.Frame(root)
        pr.grid(row=3, column=0, columnspan=2, sticky="ew", pady=(16, 4))
        self.status_var = tk.StringVar(value="")
        ttk.Label(pr, textvariable=self.status_var, style="Sub.TLabel").pack(anchor="w")
        self.pbar = ttk.Progressbar(pr, mode="determinate", maximum=1.0)
        self.pbar.pack(fill="x", pady=(4, 0))

        btns = ttk.Frame(root)
        btns.grid(row=4, column=0, columnspan=2, sticky="ew", pady=(10, 10))
        self.sync_btn = ttk.Button(btns, text="⟳   Sync now", style=self.accent,
                                   command=self.start_sync, state="disabled")
        self.sync_btn.pack(side="left", ipadx=24, ipady=6)
        self.stop_btn = ttk.Button(btns, text="Stop", command=self.stop_sync, state="disabled")
        self.stop_btn.pack(side="left", padx=10, ipady=6)

        self.log_box = ScrolledText(root, height=8, wrap="word", state="disabled",
                                    font=("Consolas", 9) if core.IS_WINDOWS else ("monospace", 9),
                                    relief="solid", borderwidth=1)
        self.log_box.grid(row=5, column=0, columnspan=2, sticky="nsew")

    # ── UI helpers ────────────────────────────────────────────────────
    def log(self, text: str):
        self.log_box.configure(state="normal")
        self.log_box.insert("end", text + "\n")
        self.log_box.see("end")
        self.log_box.configure(state="disabled")

    def browse(self):
        p = filedialog.askdirectory(initialdir=self.out_var.get(), title="Where should courses be saved?")
        if p:
            self.out_var.set(str(Path(p)))
            self._save_out()

    def downloads_path(self) -> Path:
        return Path(self.settings["downloads_dir"]) if self.settings["downloads_dir"] else core.downloads_dir()

    def choose_downloads(self):
        p = filedialog.askdirectory(initialdir=str(self.downloads_path()),
                                    title="Folder where your browser saves downloads")
        if p:
            self.settings.set("downloads_dir", str(Path(p)))
            self.log(f"Browser downloads folder: {p}")

    def _save_out(self):
        self.settings.set("output", self.out_var.get().strip())

    def _save_limits(self, _e=None):
        """Connections and speed limit: clamp what was typed, keep the saved value if it isn't a number."""
        for key, var, lo, hi in (("connections", self.conn_var, 1, 16),
                                 ("speed_limit", self.speed_var, 0, 1_000_000)):
            try:
                v = min(hi, max(lo, int(float(var.get()))))
            except ValueError:
                v = self.settings[key]
            var.set(str(v))
            if v != self.settings[key]:
                self.settings.set(key, v)

    def _opt_changed(self, key, var):
        self.settings.set(key, var.get())
        if key == "include_archived":
            self.connect()

    def _tick_all(self, on: bool):
        for v in self.course_vars.values():
            v.set(on)
        self._save_courses()

    def _save_courses(self):
        self.settings.set("excluded_courses", [cid for cid, v in self.course_vars.items() if not v.get()])

    def _busy(self, busy: bool):
        self.sync_btn.configure(state="disabled" if busy else "normal")
        self.stop_btn.configure(state="normal" if busy else "disabled")

    def populate_courses(self, courses):
        self.courses = courses
        for w in self.course_frame.winfo_children():
            w.destroy()
        self.course_vars.clear()
        if not courses:
            ttk.Label(self.course_frame, text="No courses.", style="Sub.TLabel").pack(anchor="w")
            return
        excluded = set(self.settings["excluded_courses"])
        for c in courses:
            v = tk.BooleanVar(value=c["id"] not in excluded)
            text = c["name"] + (f"  ·  {c['section']}" if c.get("section") else "")
            if c.get("courseState") == "ARCHIVED":
                text += "  (archived)"
            ttk.Checkbutton(self.course_frame, text=text, variable=v,
                            command=self._save_courses).pack(anchor="w", pady=2)
            self.course_vars[c["id"]] = v

    # ── background work ───────────────────────────────────────────────
    def _run_bg(self, fn):
        def wrapper():
            try:
                fn()
            except cdp_browser.NotSignedIn as e:
                self.q.put(("not_signed_in", str(e)))
            except core.SetupError as e:
                self.q.put(("setup_error", str(e)))
            except core.SyncCancelled:
                self.q.put(("cancelled", None))
            except Exception as e:  # network, API, disk...
                self.q.put(("error", f"{type(e).__name__}: {e}"))
        self.worker = threading.Thread(target=wrapper, daemon=True)
        self.worker.start()

    def _working(self) -> bool:
        return bool(self.worker and self.worker.is_alive())

    def connect(self):
        if self._working():
            return
        self.sync_btn.configure(state="disabled")
        self.status_var.set("Signing in to Google… (the first time, a browser tab opens)")
        archived = self.settings["include_archived"]

        def job():
            creds = core.get_credentials(interactive=True)
            classroom, drive = core.build_services(creds)
            email = core.account_email(creds, drive)
            courses = core.list_courses(classroom, archived)
            self.q.put(("connected", (classroom, drive, email, courses)))
        self._run_bg(job)

    def start_sync(self):
        if self._working():
            return
        selected = [c for c in self.courses if self.course_vars.get(c["id"]) and self.course_vars[c["id"]].get()]
        if not selected:
            if not AUTO:
                messagebox.showinfo(APP_TITLE, "Tick at least one course.")
            return
        self._save_out()
        self._save_limits()  # a value typed without Enter
        out = Path(self.out_var.get()).expanduser()
        self.stop_event.clear()
        self._busy(True)
        self.pbar["value"] = 0
        self.log(f"Syncing {len(selected)} course(s) → {out}")
        syncer = core.Syncer(
            self.classroom, self.drive, out,
            export=self.settings["export"],
            announcements=self.settings["announcements"],
            date_prefix=self.settings["date_prefix"],
            log=lambda s: self.q.put(("log", s)),
            progress=lambda f, s: self.q.put(("progress", (f, s))),
            stop_event=self.stop_event,
            mode=self.settings["download_method"],
            browser_path=self.settings["browser_path"],
            connections=self.settings["connections"],
            speed_limit=self.settings["speed_limit"],
            submissions=self.settings["include_submissions"],
            drafts=self.settings["include_drafts"],
            downloads=self.downloads_path(),
            email=getattr(self, "email", ""),
            on_mode_switch=lambda mode: self.q.put(("mode_switched", mode)),
        )
        self._run_bg(lambda: self.q.put(("done", syncer.run(selected))))

    def stop_sync(self):
        self.stop_event.set()
        self.status_var.set("Stopping after the current file…")

    def sign_out(self):
        if self._working():
            return
        core.sign_out()
        self.populate_courses([])
        self.account_lbl.configure(text="Signed out")
        self.sync_btn.configure(state="disabled")
        profiles = cdp_browser.profile_dir()  # all browsers' profiles
        if profiles.exists() and messagebox.askyesno(
                APP_TITLE, "Also remove the Google sign-in of the built-in browser used for downloads?"):
            shutil.rmtree(profiles, ignore_errors=True)
            self._signin_state(False)
        if messagebox.askyesno(APP_TITLE, "Signed out. Sign in (possibly with another account) now?"):
            self.connect()

    def browser_sign_in(self):
        if self._working():
            messagebox.showinfo(APP_TITLE, "Wait until the current sync has finished (or press Stop).")
            return
        try:
            name = cdp_browser.open_sign_in(self.settings["browser_path"])
        except core.SetupError as e:  # no Chromium browser, or Firefox chosen
            messagebox.showerror(APP_TITLE, str(e))
            return
        who = getattr(self, "email", "") or "your university account"
        messagebox.showinfo(APP_TITLE, f"A {name.title()} window opened. Sign in to Google there with {who}.\n\n"
                                       "Click OK after you have signed in and closed that window.")
        self.signin_lbl.configure(text="checking…", foreground="")
        path = self.settings["browser_path"]

        def job():
            try:
                with cdp_browser.CDPSession(cdp_browser.find_browser(path)[1]) as s:
                    self.q.put(("signin_checked", s.is_signed_in()))
            except core.SetupError:  # e.g. the window is still open
                self.q.put(("signin_checked", False))
                raise
        self._run_bg(job)

    def choose_browser(self):
        p = filedialog.askopenfilename(
            title="Choose a Chromium-based browser (Edge, Chrome, Brave, Chromium, Vivaldi)",
            filetypes=[("Programs", "*.exe")] if core.IS_WINDOWS else [("All files", "*")])
        if not p:
            if self.settings["browser_path"] and messagebox.askyesno(
                    APP_TITLE, "Go back to finding the browser automatically?"):
                self.settings.set("browser_path", "")
                self._refresh_browser()
            return
        try:
            cdp_browser.check_browser(p)
        except core.SetupError as e:
            messagebox.showerror(APP_TITLE, str(e))
            return
        self.settings.set("browser_path", str(Path(p)))
        self._refresh_browser()

    def _refresh_browser(self):
        """Show which browser the built-in mode uses and its last known sign-in state."""
        try:
            self.browser_name = cdp_browser.find_browser(self.settings["browser_path"])[0]
        except core.SetupError:
            self.browser_name = ""
        self.browser_lbl.configure(text=f"Using {self.browser_name.title()}" if self.browser_name
                                   else "No Chromium-based browser found")
        if not self.browser_name or not cdp_browser.profile_dir(self.browser_name).exists():
            self._signin_state(False, remember=False)
        else:
            self._signin_state(self.settings["signed_in_browser"] == self.browser_name or None, remember=False)

    def _signin_state(self, ok, remember=True):
        text, color = {True: ("✓ signed in", "#107c10"), False: ("✗ not signed in", "#c42b1c"),
                       None: ("sign-in not checked", "")}[ok]
        self.signin_lbl.configure(text=text, foreground=color)
        if remember and ok is not None:
            self.settings.set("signed_in_browser", self.browser_name if ok else "")

    def _poll(self):
        try:
            while True:
                kind, data = self.q.get_nowait()
                getattr(self, f"_on_{kind}")(data)
        except queue.Empty:
            pass
        self.after(100, self._poll)

    # queue handlers (run on the UI thread)
    def _on_log(self, s):
        self.log(s)

    def _on_progress(self, data):
        frac, text = data
        self.pbar["value"] = frac
        self.status_var.set(text)

    def _on_connected(self, data):
        self.classroom, self.drive, email, courses = data
        self.email = email
        self.account_lbl.configure(text=email or "Signed in")
        self.populate_courses(courses)
        self.status_var.set(f"{len(courses)} course(s) found. Ready.")
        self._busy(False)
        if AUTO or self.settings["sync_on_open"]:
            self.after(300, self.start_sync)

    def _on_signin_checked(self, ok):
        self._signin_state(ok)

    def _on_not_signed_in(self, msg):
        self._busy(False)
        self._signin_state(False)
        self.status_var.set("Sync stopped — the built-in browser isn't signed in to Google.")
        self.log(msg)
        if AUTO:
            self.after(3000, self.destroy)
        elif messagebox.askyesno(APP_TITLE, msg + "\n\nOpen the sign-in window now?"):
            self.browser_sign_in()

    def _on_mode_switched(self, mode):
        self.settings.set("download_method", mode)
        self.method_var.set(METHODS[mode])
        if AUTO:
            return
        if mode == "chromium":
            self._signin_state(True)
            messagebox.showinfo(APP_TITLE,
                "Your university blocks apps from reading Google Drive, so Classroom Sync now "
                f"downloads through its own hidden copy of {self.browser_name.title() or 'your browser'}, "
                "signed in to your account.\n\n"
                "Nothing opens on screen. Only new files are downloaded on later syncs.")
        else:
            messagebox.showinfo(APP_TITLE,
                "Your university blocks apps from reading Google Drive, so Classroom Sync will "
                "download through your web browser instead.\n\n"
                "• Download tabs will open in your default browser (they close by themselves).\n"
                f"• Keep that browser signed in to {getattr(self, 'email', '') or 'your university account'}.\n"
                "• Turn OFF “Ask where to save each file” in the browser.\n"
                "• Don't download other things while it syncs.\n\n"
                "Only new files are downloaded on later syncs.")

    def _on_done(self, stats):
        self._busy(False)
        mine = f" ({stats['submitted']} of them my turned-in files)" if stats.get("submitted") else ""
        msg = (f"Done — {stats['new']} new, {stats['updated']} updated{mine}, "
               f"{stats['unchanged']} unchanged, {stats['failed']} failed.")
        self.status_var.set(msg)
        self.log(msg)
        if AUTO:
            self.after(1500, self.destroy)

    def _on_cancelled(self, _):
        self._busy(False)
        self.status_var.set("Stopped. Press Sync again to continue where it left off.")
        self.log("Stopped.")

    def _on_setup_error(self, msg):
        connected = self.classroom is not None
        self.status_var.set("Sync stopped — see the message." if connected else "Not connected.")
        self.log(msg)
        self.stop_btn.configure(state="disabled")
        self.sync_btn.configure(state="normal" if connected else "disabled")
        if not core.client_secrets_path():
            self.show_setup()
        elif AUTO:
            self.after(3000, self.destroy)
        else:
            messagebox.showwarning(APP_TITLE, msg)

    def _on_error(self, msg):
        self._busy(False)
        self.status_var.set("Something went wrong — see the log below.")
        self.log("ERROR: " + msg)
        if AUTO:
            self.after(3000, self.destroy)


if __name__ == "__main__":
    App().mainloop()
