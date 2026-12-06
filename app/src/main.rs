//! Classroom Sync — one-click offline copy of your Google Classroom (port of `legacy-python/app.py`).
//!
//! `ClassroomSync.exe` opens the window; `ClassroomSync.exe --auto` syncs at once and then closes
//! (what "Sync when Windows starts" runs). The sync runs on a worker thread; it talks to the
//! window only through `post` (slint's event-loop queue), never touching the UI itself.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod logfile;
mod settings;
mod win;

slint::include_modules!();

use classroom_core::auth::{self, Client, TokenStore};
use classroom_core::google::{self, Course, Google};
use classroom_core::naming::py_title;
use classroom_core::{Error, Log, Options, Stats, Stop, Syncer, paths};
use logfile::LogFile;
use serde_json::json;
use settings::Settings;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

const APP_TITLE: &str = "Classroom Sync";
const CONSOLE_URL: &str = "https://console.cloud.google.com/apis/credentials";
/// settings "download_method" values, in the combobox's order (D1: no default-browser mode)
const METHODS: [&str; 3] = ["auto", "api", "chromium"];
const EXPORTS: [&str; 2] = ["office", "pdf"];
const THEMES: [&str; 3] = ["system", "light", "dark"];
/// lines kept in the log view (bug d8); everything also goes to sync.log
const LOG_LINES: usize = 2000;

/// What the worker tells the window.
enum Msg {
    Log(String),
    Progress(f64, String),
    Connected(Arc<Google>, String, Vec<Course>),
    SigninChecked(bool),
    NotSignedIn(String),
    ModeSwitched(String),
    Done(Stats),
    Cancelled,
    SetupError(String),
    Error(String),
}

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// From any thread: deliver msg to the window on the UI thread.
fn post(msg: Msg) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = APP.with(|a| a.borrow().clone()) {
            app.handle(msg);
        }
    });
}

/// Palette plus the title bar.
fn apply_theme(ui: &AppWindow, i: i32) {
    use slint::winit_030::WinitWindowAccessor;
    ui.invoke_apply_theme(i);
    ui.window().with_winit_window(|w| w.set_theme(winit_theme(i))); // None before the window exists: see main()
}

/// The title bar's theme; None follows Windows, live.
fn winit_theme(i: i32) -> Option<slint::winit_030::winit::window::Theme> {
    use slint::winit_030::winit::window::Theme;
    [None, Some(Theme::Light), Some(Theme::Dark)][i.clamp(0, 2) as usize]
}

fn index_of(list: &[&str], v: &str) -> i32 {
    list.iter().position(|x| *x == v).unwrap_or(0) as i32
}

struct App {
    ui: slint::Weak<AppWindow>,
    auto: bool,
    settings: RefCell<Settings>,
    logfile: LogFile,
    courses: RefCell<Vec<Course>>,
    course_model: Rc<VecModel<CourseRow>>,
    log_model: Rc<VecModel<SharedString>>,
    google: RefCell<Option<Arc<Google>>>,
    email: RefCell<String>,
    browser_name: RefCell<String>,
    worker: RefCell<Option<JoinHandle<()>>>,
    stop: Stop,
}

// ── dialogs (none in --auto) ─────────────────────────────────────────

fn dialog(level: rfd::MessageLevel, buttons: rfd::MessageButtons, msg: &str) -> rfd::MessageDialogResult {
    rfd::MessageDialog::new().set_title(APP_TITLE).set_description(msg).set_level(level).set_buttons(buttons).show()
}
fn info(msg: &str) {
    dialog(rfd::MessageLevel::Info, rfd::MessageButtons::Ok, msg);
}
fn warn(msg: &str) {
    dialog(rfd::MessageLevel::Warning, rfd::MessageButtons::Ok, msg);
}
fn error(msg: &str) {
    dialog(rfd::MessageLevel::Error, rfd::MessageButtons::Ok, msg);
}
fn ask(msg: &str) -> bool {
    dialog(rfd::MessageLevel::Info, rfd::MessageButtons::YesNo, msg) == rfd::MessageDialogResult::Yes
}

impl App {
    fn ui(&self) -> AppWindow {
        self.ui.upgrade().expect("window alive")
    }

    fn set(&self, k: &str, v: serde_json::Value) {
        self.settings.borrow_mut().set(k, v);
    }
    fn s(&self, k: &str) -> String {
        self.settings.borrow().str(k)
    }
    fn b(&self, k: &str) -> bool {
        self.settings.borrow().bool(k)
    }

    // ── UI helpers ─────────────────────────────────────────────────────

    fn log(&self, text: &str) {
        self.logfile.write(text);
        for line in text.split('\n') {
            self.log_model.push(line.into());
        }
        let extra = self.log_model.row_count().saturating_sub(LOG_LINES);
        for _ in 0..extra {
            self.log_model.remove(0);
        }
        let ui = self.ui();
        ui.set_log_serial(ui.get_log_serial().wrapping_add(1));
    }

    fn status(&self, s: &str) {
        self.ui().set_status(s.into());
    }

    fn busy(&self, busy: bool) {
        let ui = self.ui();
        ui.set_sync_enabled(!busy);
        ui.set_stop_enabled(busy);
    }

    fn working(&self) -> bool {
        self.worker.borrow().as_ref().is_some_and(|h| !h.is_finished())
    }

    fn close_later(&self, ms: u64) {
        slint::Timer::single_shot(Duration::from_millis(ms), || {
            let _ = slint::quit_event_loop();
        });
    }

    fn load_settings_into_ui(&self) {
        let ui = self.ui();
        let s = self.settings.borrow();
        ui.set_output(s.str("output").into());
        ui.set_export_index(index_of(&EXPORTS, &s.str("export")));
        ui.set_method_index(index_of(&METHODS, &s.str("download_method")));
        ui.set_theme_index(index_of(&THEMES, &s.str("theme")));
        ui.set_connections((s.num("connections") as i32).clamp(1, 16));
        ui.set_speed((s.num("speed_limit") as i64).to_string().into());
        ui.set_announcements(s.bool("announcements"));
        ui.set_include_archived(s.bool("include_archived"));
        ui.set_date_prefix(s.bool("date_prefix"));
        ui.set_sync_on_open(s.bool("sync_on_open"));
        ui.set_submissions(s.bool("include_submissions"));
        ui.set_drafts(s.bool("include_drafts"));
        ui.set_show_autostart(cfg!(windows));
        ui.set_autostart(win::autostart_enabled());
        apply_theme(&ui, index_of(&THEMES, &s.str("theme")));
    }

    fn populate_courses(&self, courses: Vec<Course>) {
        let excluded = self.settings.borrow().strings("excluded_courses");
        let rows: Vec<CourseRow> = courses
            .iter()
            .map(|c| {
                let mut text = c.name.clone();
                if let Some(s) = c.section.as_deref().filter(|s| !s.is_empty()) {
                    text += &format!("  ·  {s}");
                }
                if c.course_state.as_deref() == Some("ARCHIVED") {
                    text += "  (archived)";
                }
                CourseRow { id: c.id.as_str().into(), text: text.into(), checked: !excluded.contains(&c.id) }
            })
            .collect();
        self.course_model.set_vec(rows);
        self.ui().set_courses_note(if courses.is_empty() { "No courses.".into() } else { "".into() });
        *self.courses.borrow_mut() = courses;
    }

    fn save_courses(&self) {
        let excluded: Vec<String> = self.course_model.iter().filter(|r| !r.checked).map(|r| r.id.to_string()).collect();
        self.set("excluded_courses", json!(excluded));
    }

    fn save_out(&self) {
        let out = self.ui().get_output().trim().to_string();
        if out != self.s("output") {
            self.set("output", json!(out));
        }
    }

    /// Connections and speed limit: clamp what was typed; junk keeps the saved value.
    fn save_limits(&self) {
        let ui = self.ui();
        let conn = ui.get_connections().clamp(1, 16) as i64;
        let speed = ui.get_speed().trim().parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| (v as i64).clamp(0, 1_000_000))
            .unwrap_or(self.settings.borrow().num("speed_limit") as i64);
        ui.set_connections(conn as i32);
        ui.set_speed(speed.to_string().into());
        for (k, v) in [("connections", conn), ("speed_limit", speed)] {
            if self.settings.borrow().num(k) as i64 != v {
                self.set(k, json!(v));
            }
        }
    }

    // ── background work ────────────────────────────────────────────────

    fn run_bg(&self, job: impl FnOnce() -> classroom_core::Result<()> + Send + 'static) {
        let h = std::thread::spawn(move || match job() {
            Ok(()) => {}
            Err(Error::NotSignedIn(m)) => post(Msg::NotSignedIn(m)),
            Err(Error::Cancelled) => post(Msg::Cancelled),
            Err(e) if e.is_setup() => post(Msg::SetupError(e.to_string())),
            Err(e) => post(Msg::Error(format!("{}: {e}", e.kind()))), // network, API, disk...
        });
        *self.worker.borrow_mut() = Some(h);
    }

    fn connect(&self) {
        if self.working() {
            return;
        }
        self.ui().set_sync_enabled(false);
        self.status("Signing in to Google… (the first time, a browser tab opens)");
        let archived = self.b("include_archived");
        let interactive = !self.auto; // --auto at Windows login never waits for a sign-in tab (bug d5)
        self.run_bg(move || {
            let session = auth::get_credentials(interactive, &TokenStore::default(), google::agent())?;
            let g = Google::new(session);
            let email = google::account_email(&g);
            let courses = google::list_courses(&g, archived)?;
            post(Msg::Connected(Arc::new(g), email, courses));
            Ok(())
        });
    }

    fn start_sync(&self) {
        if self.working() {
            return;
        }
        let selected: Vec<Course> = {
            let ticked: Vec<String> = self.course_model.iter().filter(|r| r.checked).map(|r| r.id.to_string()).collect();
            self.courses.borrow().iter().filter(|c| ticked.contains(&c.id)).cloned().collect()
        };
        if selected.is_empty() {
            if self.auto {
                self.log("Tick at least one course."); // bug d5: --auto used to stay open
                self.close_later(3000);
            } else {
                info("Tick at least one course.");
            }
            return;
        }
        let Some(g) = self.google.borrow().clone() else { return };
        self.save_out();
        self.save_limits(); // a value typed without Enter
        let out = PathBuf::from(self.s("output"));
        self.stop.clear();
        self.busy(true);
        self.ui().set_progress(0.0);
        self.log(&format!("Syncing {} course(s) → {}", selected.len(), out.display()));
        let o = {
            let s = self.settings.borrow();
            Options {
                export: s.str("export"),
                announcements: s.bool("announcements"),
                date_prefix: s.bool("date_prefix"),
                dry_run: false,
                mode: s.str("download_method"),
                email: self.email.borrow().clone(),
                browser_path: s.str("browser_path"),
                connections: s.num("connections"),
                speed_limit: s.num("speed_limit"),
                submissions: s.bool("include_submissions"),
                drafts: s.bool("include_drafts"),
            }
        };
        let stop = self.stop.clone();
        self.run_bg(move || {
            let log: Log = Arc::new(|s: &str| post(Msg::Log(s.to_string())));
            let stats = Syncer::new(&g, out, o)
                .log(log)
                .progress(|f, s| post(Msg::Progress(f, s.to_string())))
                .stop(stop)
                .on_mode_switch(|m| post(Msg::ModeSwitched(m.to_string())))
                .browser(&cdp::Cdp)
                .run(&selected)?;
            post(Msg::Done(stats));
            Ok(())
        });
    }

    fn stop_sync(&self) {
        self.stop.set();
        self.status("Stopping after the current file…");
    }

    fn choose_secrets(&self) {
        let Some(p) = rfd::FileDialog::new()
            .set_title("Select the downloaded OAuth client JSON")
            .add_filter("JSON", &["json"])
            .add_filter("All files", &["*"])
            .pick_file()
        else {
            return;
        };
        let checked = std::fs::read_to_string(&p).map_err(Error::Io).and_then(|t| Client::from_json(&t));
        if let Err(e) = checked {
            error(&format!("That file doesn't look right:\n\n{e}"));
            return;
        }
        if let Err(e) = std::fs::copy(&p, paths::config_dir().join("credentials.json")) {
            error(&format!("That file doesn't look right:\n\n{e}"));
            return;
        }
        self.ui().set_setup(false);
        self.connect();
    }

    fn sign_out(&self) {
        if self.working() {
            return;
        }
        auth::sign_out(&TokenStore::default());
        self.populate_courses(vec![]);
        *self.google.borrow_mut() = None;
        self.ui().set_account("Signed out".into());
        self.ui().set_sync_enabled(false);
        let profiles = cdp::profile_dir(""); // all browsers' profiles
        if profiles.exists() && ask("Also remove the Google sign-in of the built-in browser used for downloads?") {
            let _ = std::fs::remove_dir_all(&profiles);
            self.signin_state(Some(false), true);
        }
        if ask("Signed out. Sign in (possibly with another account) now?") {
            self.connect();
        }
    }

    fn browser_sign_in(&self) {
        if self.working() {
            info("Wait until the current sync has finished (or press Stop).");
            return;
        }
        let path = self.s("browser_path");
        let name = match cdp::open_sign_in(&path) {
            Ok(n) => n,
            Err(e) => return error(&e.to_string()), // no Chromium browser, or Firefox chosen
        };
        let who = Some(self.email.borrow().clone()).filter(|e| !e.is_empty()).unwrap_or("your university account".into());
        info(&format!(
            "A {} window opened. Sign in to Google there with {who}.\n\nClick OK after you have signed in and closed that window.",
            py_title(&name)
        ));
        self.ui().set_signin_state(3);
        self.run_bg(move || {
            let checked = cdp::find_browser(&path).and_then(|(_, exe)| {
                let s = cdp::Session::start(&cdp::Config::new(&exe), &cdp::spawn)?;
                s.is_signed_in()
            });
            post(Msg::SigninChecked(*checked.as_ref().unwrap_or(&false)));
            checked.map(|_| ()) // e.g. the window is still open: shown as a warning
        });
    }

    fn choose_browser(&self) {
        let picked = rfd::FileDialog::new()
            .set_title("Choose a Chromium-based browser (Edge, Chrome, Brave, Chromium, Vivaldi)")
            .add_filter(if cfg!(windows) { "Programs" } else { "All files" }, if cfg!(windows) { &["exe"] } else { &["*"] })
            .pick_file();
        let Some(p) = picked else {
            if !self.s("browser_path").is_empty() && ask("Go back to finding the browser automatically?") {
                self.set("browser_path", json!(""));
                self.refresh_browser();
            }
            return;
        };
        let p = p.to_string_lossy().into_owned();
        if let Err(e) = cdp::check_browser(&p) {
            return error(&e.to_string());
        }
        self.set("browser_path", json!(p));
        self.refresh_browser();
    }

    /// Which browser the built-in mode uses and its last known sign-in state.
    fn refresh_browser(&self) {
        let name = cdp::find_browser(&self.s("browser_path")).map(|(n, _)| n).unwrap_or_default();
        self.ui().set_browser_text(if name.is_empty() { "No Chromium-based browser found".into() } else { format!("Using {}", py_title(&name)).into() });
        let state = if name.is_empty() || !cdp::profile_dir(&name).exists() {
            Some(false)
        } else if self.s("signed_in_browser") == name {
            Some(true)
        } else {
            None
        };
        *self.browser_name.borrow_mut() = name;
        self.signin_state(state, false);
    }

    fn signin_state(&self, ok: Option<bool>, remember: bool) {
        self.ui().set_signin_state(match ok {
            Some(true) => 1,
            Some(false) => 2,
            None => 0,
        });
        if remember && let Some(ok) = ok {
            let name = if ok { self.browser_name.borrow().clone() } else { String::new() };
            self.set("signed_in_browser", json!(name));
        }
    }

    // ── worker messages (UI thread) ────────────────────────────────────

    fn handle(&self, msg: Msg) {
        match msg {
            Msg::Log(s) => self.log(&s),
            Msg::Progress(f, s) => {
                self.ui().set_progress(f as f32);
                self.status(&s);
            }
            Msg::Connected(g, email, courses) => {
                let n = courses.len();
                *self.google.borrow_mut() = Some(g);
                self.ui().set_account(if email.is_empty() { "Signed in".into() } else { email.as_str().into() });
                *self.email.borrow_mut() = email;
                self.populate_courses(courses);
                self.status(&format!("{n} course(s) found. Ready."));
                self.busy(false);
                if self.auto || self.b("sync_on_open") {
                    slint::Timer::single_shot(Duration::from_millis(300), || {
                        if let Some(app) = APP.with(|a| a.borrow().clone()) {
                            app.start_sync();
                        }
                    });
                }
            }
            Msg::SigninChecked(ok) => self.signin_state(Some(ok), true),
            Msg::NotSignedIn(m) => {
                self.busy(false);
                self.signin_state(Some(false), true);
                self.status("Sync stopped — the built-in browser isn't signed in to Google.");
                self.log(&m);
                if self.auto {
                    self.close_later(3000);
                } else if ask(&format!("{m}\n\nOpen the sign-in window now?")) {
                    self.browser_sign_in();
                }
            }
            Msg::ModeSwitched(mode) => {
                self.set("download_method", json!(mode));
                self.ui().set_method_index(index_of(&METHODS, &mode));
                if !self.auto && mode == "chromium" {
                    self.signin_state(Some(true), true);
                    let name = py_title(&self.browser_name.borrow());
                    info(&format!(
                        "Your university blocks apps from reading Google Drive, so Classroom Sync now downloads through its own \
                         hidden copy of {}, signed in to your account.\n\nNothing opens on screen. Only new files are downloaded on later syncs.",
                        if name.is_empty() { "your browser".to_string() } else { name }
                    ));
                }
            }
            Msg::Done(st) => {
                self.busy(false);
                let mine = if st.submitted > 0 { format!(" ({} of them my turned-in files)", st.submitted) } else { String::new() };
                let msg = format!("Done — {} new, {} updated{mine}, {} unchanged, {} failed.", st.new, st.updated, st.unchanged, st.failed);
                self.status(&msg);
                self.log(&msg);
                if self.auto {
                    self.close_later(1500);
                }
            }
            Msg::Cancelled => {
                self.busy(false);
                self.status("Stopped. Press Sync again to continue where it left off.");
                self.log("Stopped.");
            }
            Msg::SetupError(m) => {
                let connected = self.google.borrow().is_some();
                self.status(if connected { "Sync stopped — see the message." } else { "Not connected." });
                self.log(&m);
                self.ui().set_stop_enabled(false);
                self.ui().set_sync_enabled(connected);
                if self.auto {
                    self.close_later(3000); // also with no credentials.json: no wizard at login (bug d5)
                } else if paths::client_secrets_path().is_none() {
                    self.ui().set_setup(true);
                } else {
                    warn(&m);
                }
            }
            Msg::Error(m) => {
                self.busy(false);
                self.status("Something went wrong — see the log below.");
                self.log(&format!("ERROR: {m}"));
                if self.auto {
                    self.close_later(3000);
                }
            }
        }
    }
}

/// Wires a callback to the App (looked up at call time, so no Rc cycle through the window).
fn with_app(f: impl Fn(&App)) -> impl Fn() {
    move || {
        if let Some(app) = APP.with(|a| a.borrow().clone()) {
            f(&app);
        }
    }
}

fn app() -> Option<Rc<App>> {
    APP.with(|a| a.borrow().clone())
}

fn wire(ui: &AppWindow) {
    ui.on_open_console(|| auth::open_browser(CONSOLE_URL));
    ui.on_choose_secrets(with_app(App::choose_secrets));
    ui.on_sign_out(with_app(App::sign_out));
    ui.on_output_committed(|_| {
        if let Some(a) = app() {
            a.save_out();
        }
    });
    ui.on_browse(with_app(|a| {
        let start = a.s("output");
        if let Some(p) = rfd::FileDialog::new().set_title("Where should courses be saved?").set_directory(&start).pick_folder() {
            a.ui().set_output(p.to_string_lossy().as_ref().into());
            a.save_out();
        }
    }));
    ui.on_open_folder(with_app(|a| win::open_path(&PathBuf::from(a.ui().get_output().as_str()))));
    ui.on_tick_all(|on| {
        if let Some(a) = app() {
            for i in 0..a.course_model.row_count() {
                let mut r = a.course_model.row_data(i).unwrap();
                r.checked = on;
                a.course_model.set_row_data(i, r);
            }
            a.save_courses();
        }
    });
    ui.on_refresh(with_app(App::connect));
    ui.on_course_toggled(|i, on| {
        if let Some(a) = app() {
            if let Some(mut r) = a.course_model.row_data(i as usize) {
                r.checked = on;
                a.course_model.set_row_data(i as usize, r);
            }
            a.save_courses();
        }
    });
    ui.on_export_changed(|i| {
        if let Some(a) = app() {
            a.set("export", json!(EXPORTS[i.clamp(0, 1) as usize]));
        }
    });
    ui.on_method_changed(|i| {
        if let Some(a) = app() {
            a.set("download_method", json!(METHODS[i.clamp(0, 2) as usize]));
        }
    });
    ui.on_theme_changed(|i| {
        if let Some(a) = app() {
            a.set("theme", json!(THEMES[i.clamp(0, 2) as usize]));
            apply_theme(&a.ui(), i);
        }
    });
    ui.on_browser_sign_in(with_app(App::browser_sign_in));
    ui.on_choose_browser(with_app(App::choose_browser));
    ui.on_connections_changed(|_| {
        if let Some(a) = app() {
            a.save_limits();
        }
    });
    ui.on_speed_committed(|_| {
        if let Some(a) = app() {
            a.save_limits();
        }
    });
    ui.on_option_toggled(|key, on| {
        if let Some(a) = app() {
            a.set(key.as_str(), json!(on));
            if key == "include_archived" {
                a.connect();
            }
        }
    });
    ui.on_autostart_toggled(|on| {
        win::set_autostart(on);
        if let Some(a) = app() {
            a.ui().set_autostart(win::autostart_enabled()); // what the registry really says
        }
    });
    ui.on_sync(with_app(App::start_sync));
    ui.on_stop(with_app(App::stop_sync));
}

fn main() -> Result<(), slint::PlatformError> {
    paths::load_dotenv();
    let auto = std::env::args().skip(1).any(|a| a == "--auto");
    if !win::single_instance() {
        if !auto {
            win::bring_forward(APP_TITLE); // bug d6: one sync per Classroom folder
        }
        return Ok(());
    }
    let height = win::work_area_height().map_or(830.0, |h| (h - 80.0).min(830.0)); // never off-screen
    let config = paths::config_dir();
    #[cfg(bundled_credentials)] // Python's order: %APPDATA% copy first, then the one built into the exe
    if paths::client_secrets_path().is_none() {
        let _ = std::fs::write(config.join("credentials.json"), include_bytes!(env!("CLASSROOM_SYNC_BUNDLE")));
    }
    let settings = Settings::load(&config);
    let start_theme = winit_theme(index_of(&THEMES, &settings.str("theme")));
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(move |a| a.with_theme(start_theme)) // the title bar from the first frame
        .select()?;
    let ui = AppWindow::new()?;
    ui.set_start_height(height);
    let app = Rc::new(App {
        ui: ui.as_weak(),
        auto,
        settings: RefCell::new(settings),
        logfile: LogFile::open(&config),
        courses: RefCell::new(vec![]),
        course_model: Rc::new(VecModel::default()),
        log_model: Rc::new(VecModel::default()),
        google: RefCell::new(None),
        email: RefCell::new(String::new()),
        browser_name: RefCell::new(String::new()),
        worker: RefCell::new(None),
        stop: Stop::new(),
    });
    ui.set_courses(ModelRc::from(app.course_model.clone()));
    ui.set_log(ModelRc::from(app.log_model.clone()));
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));
    wire(&ui);
    app.load_settings_into_ui();
    app.refresh_browser();
    if paths::client_secrets_path().is_some() {
        app.connect();
    } else if auto {
        app.log("No Google OAuth client (credentials.json) configured."); // bug d5: no wizard at login
        app.close_later(3000);
    } else {
        ui.set_setup(true);
    }
    ui.run()?;
    APP.with(|a| a.borrow_mut().take()); // drop the App before the window
    Ok(())
}
