//! The sync engine (port of `Syncer`). API mode downloads through the Drive API; `chromium` mode
//! through a browser session that a [`BrowserProvider`] (crate `cdp`) starts on demand.

use crate::engine::{self, Answer, Download, Limiter};
use crate::google::{self, Attachment, Course, DriveFile, FileMeta, Google, Item, Submission};
use crate::manifest::Manifest;
use crate::naming::{self, local_date, local_minutes, parse_time, py_stem, py_strip, py_suffix, py_title, quote, sanitize, set_mtime};
use crate::paths::{config_dir, env_number};
use crate::{Error, Log, Result, Stop};
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

pub const MODES: [&str; 3] = ["auto", "api", "chromium"]; // auto = API, falling back when Drive is blocked
/// `edge` = the Edge-only first CDP version; `browser` = the old default-browser mode (dropped, D1).
pub fn mode_alias(m: &str) -> &str {
    match m {
        "edge" | "browser" => "chromium",
        m => m,
    }
}
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const SHORTCUT_MIME: &str = "application/vnd.google-apps.shortcut";
pub const SUBMITTED_DIR: &str = "Turned in"; // my own work, inside the assignment's folder
pub const DRAFTS_DIR: &str = "_not turned in yet"; // inside SUBMITTED_DIR, only with drafts
pub const DRIVE_FILE_URL: &str = "https://drive.usercontent.google.com/download?";
pub const RETRY_FAILED_AFTER: f64 = 86400.0; // s: a file that didn't download is tried again a day later
pub const NOT_SIGNED_IN: &str = "The built-in browser isn't signed in to Google (or not with your Classroom account).\n\n\
     Click “Sign in to Google for downloads…”, sign in with your university account, close that window, then Sync again.";

fn sub_state(s: &str) -> Option<&'static str> {
    match s {
        "TURNED_IN" => Some("Turned in"),
        "RETURNED" => Some("Returned"),
        _ => None,
    }
}

fn export_for(export: &str, mime: &str) -> Option<(&'static str, &'static str)> {
    let pdf = ("application/pdf", ".pdf");
    let kind = mime.strip_prefix("application/vnd.google-apps.")?;
    if export == "pdf" {
        return ["document", "spreadsheet", "presentation", "drawing"].contains(&kind).then_some(pdf);
    }
    Some(match kind {
        "document" => ("application/vnd.openxmlformats-officedocument.wordprocessingml.document", ".docx"),
        "spreadsheet" => ("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", ".xlsx"),
        "presentation" => ("application/vnd.openxmlformats-officedocument.presentationml.presentation", ".pptx"),
        "drawing" => pdf,
        _ => return None,
    })
}

/// The URL a signed-in browser downloads a Classroom Drive attachment from (None: keep as a link).
pub fn browser_download_url(df: &DriveFile, export: &str, email: &str) -> Option<String> {
    let link = df.alternate_link.as_deref().unwrap_or("");
    let au = if email.is_empty() { String::new() } else { format!("&authuser={}", quote(email)) };
    if ["/forms/", "/folders/", "sites.google.", "/jamboard/"].iter().any(|k| link.contains(k)) {
        return None; // can't be downloaded as a file — kept as a link
    }
    for (marker, path, office) in [
        ("/document/", "document", "docx"),
        ("/spreadsheets/", "spreadsheets", "xlsx"),
        ("/presentation/", "presentation", "pptx"),
        ("/drawings/", "drawings", "pdf"),
    ] {
        if link.contains(marker) {
            let fmt = if export == "pdf" { "pdf" } else { office };
            return Some(format!("https://docs.google.com/{path}/d/{}/export?format={fmt}{au}", df.id));
        }
    }
    // Straight to Drive's file host: drive.google.com/uc redirects there but drops confirm=t,
    // so large files stopped at the "can't scan for viruses" page and never downloaded.
    Some(format!("{DRIVE_FILE_URL}id={}&export=download&confirm=t{au}", df.id))
}

/// course id → folder name (course name; ` - section` only on duplicates; then ` (2)`… if still equal).
pub fn course_folder_names(courses: &[Course]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut used: HashSet<String> = HashSet::new();
    for c in courses {
        let mut label = c.name.clone();
        if courses.iter().filter(|o| o.name == c.name).count() > 1
            && let Some(s) = c.section.as_deref().filter(|s| !s.is_empty()) {
                label = format!("{label} - {s}");
            }
        let base = label.clone();
        let mut n = 2;
        while !used.insert(label.clone()) {
            label = format!("{base} ({n})"); // fix: two same-name courses without a section shared a folder
            n += 1;
        }
        out.insert(c.id.clone(), label);
    }
    out
}

/// A browser download: (file, the browser's suggested file name).
pub type Got = Option<(PathBuf, String)>;

/// The built-in browser's session (crate `cdp`). Dropping it must close the browser.
pub trait Browser: Send + Sync {
    /// Download url → (staged file, suggested name), None when no download starts.
    /// Errors: Refused (Google's error page), NotSignedIn, Cancelled.
    fn download(&self, url: &str, stop: &Stop) -> Result<Got>;
    /// One range request run inside the browser (download engine transport).
    fn fetch(&self, url: &str, start: u64, end: u64, stop: &Stop) -> Result<Answer>;
    /// Where url ends up after its redirects.
    fn resolve(&self, url: &str) -> Result<String>;
    fn is_signed_in(&self) -> Result<bool>;
}

/// Finds and starts the built-in browser.
pub trait BrowserProvider {
    /// (name, exe); Err(NoBrowser) or Err(Setup) for Firefox.
    fn find(&self, preferred: &str) -> Result<(String, String)>;
    fn sandboxed(&self, exe: &str) -> bool;
    /// `stop` also ends the start itself and every wait of the session.
    fn start(&self, exe: &str, stop: &Stop) -> Result<Box<dyn Browser>>;
}

#[derive(Clone, Debug)]
pub struct Options {
    pub export: String,
    pub announcements: bool,
    pub date_prefix: bool,
    pub dry_run: bool,
    pub mode: String,
    pub email: String,
    pub browser_path: String,
    pub connections: f64,
    /// KB/s, 0 = none
    pub speed_limit: f64,
    pub submissions: bool,
    pub drafts: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            export: "office".into(),
            announcements: false,
            date_prefix: true,
            dry_run: false,
            mode: "auto".into(),
            email: String::new(),
            browser_path: String::new(),
            connections: 4.0,
            speed_limit: 0.0,
            submissions: true,
            drafts: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub new: u32,
    pub updated: u32,
    pub unchanged: u32,
    pub failed: u32,
    /// how many of new + updated were my own files
    pub submitted: u32,
}

impl fmt::Display for Stats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{{'new': {}, 'updated': {}, 'unchanged': {}, 'failed': {}, 'submitted': {}}}",
               self.new, self.updated, self.unchanged, self.failed, self.submitted)
    }
}

enum Action {
    New,
    Updated,
}

/// What a prefetch thread needs (shared, read-only).
struct FetchCtx<'a> {
    session: &'a dyn Browser,
    limiter: &'a Limiter,
    parts: &'a Path,
    connections: usize,
    stop: &'a Stop,
    log: &'a Log,
    export: &'a str,
    email: &'a str,
}

pub struct Syncer<'a> {
    google: &'a Google,
    provider: Option<&'a dyn BrowserProvider>,
    root: PathBuf,
    export: String,
    announcements: bool,
    date_prefix: bool,
    dry_run: bool,
    pub mode: String,
    email: String,
    browser_path: String,
    pub submissions: bool,
    pub drafts: bool,
    pub parallel: usize,
    pub connections: usize,
    /// B/s
    pub speed_limit: f64,
    log: Log,
    progress: Box<dyn Fn(f64, &str) + 'a>,
    stop: Stop,
    on_mode_switch: Box<dyn Fn(&str) + 'a>,
    cdp: Option<Box<dyn Browser>>,
    limiter: Option<Limiter>,
    parts: PathBuf,
    prefetched: HashMap<String, Result<Got>>,
    browser_ok: u32,
    browser_fail_streak: u32,
    win_names: bool,
    pub manifest: Manifest,
    taken: HashSet<String>,
    stats: Stats,
    seen_reasons: HashSet<String>,
}

/// Set key for a path: Windows compares paths case-insensitively (like Python's WindowsPath).
fn pkey(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    if cfg!(windows) { s.to_lowercase() } else { s }
}

fn same_path(a: &Path, b: &Path) -> bool {
    pkey(a) == pkey(b)
}

impl<'a> Syncer<'a> {
    pub fn new(google: &'a Google, root: impl Into<PathBuf>, o: Options) -> Self {
        let root: PathBuf = root.into();
        let env_mode = std::env::var("CLASSROOM_SYNC_MODE").unwrap_or_default().trim().to_lowercase();
        let mode = if env_mode.is_empty() { o.mode.clone() } else { env_mode };
        // WSL writing onto a Windows drive needs Windows-safe names too.
        let win_names = cfg!(windows)
            || std::path::absolute(&root).is_ok_and(|p| p.to_string_lossy().starts_with("/mnt/"));
        let mut manifest = Manifest::load(&root);
        manifest.migrate_keys();
        Syncer {
            google,
            provider: None,
            export: o.export.clone(),
            announcements: o.announcements,
            date_prefix: o.date_prefix,
            dry_run: o.dry_run,
            mode: mode_alias(&mode).to_string(),
            email: o.email.clone(),
            browser_path: o.browser_path.clone(),
            // my own turned-in work (GUI settings; the env vars override them, 1|0)
            submissions: env_number("CLASSROOM_SYNC_SUBMISSIONS", f64::from(u8::from(o.submissions))) != 0.0,
            drafts: env_number("CLASSROOM_SYNC_DRAFTS", f64::from(u8::from(o.drafts))) != 0.0,
            parallel: env_number("CLASSROOM_SYNC_BROWSER_PARALLEL", 1.0).clamp(1.0, 4.0) as usize,
            connections: env_number("CLASSROOM_SYNC_CONNECTIONS", o.connections).clamp(1.0, 16.0) as usize,
            speed_limit: env_number("CLASSROOM_SYNC_SPEED_LIMIT", o.speed_limit).max(0.0) * 1024.0,
            log: Arc::new(|s| println!("{s}")),
            progress: Box::new(|_, _| {}),
            stop: Stop::new(),
            on_mode_switch: Box::new(|_| {}),
            cdp: None,
            limiter: None,
            parts: config_dir().join("partial"), // unfinished downloads, resumed by Drive file ID
            prefetched: HashMap::new(),
            browser_ok: 0,
            browser_fail_streak: 0,
            win_names,
            manifest,
            taken: HashSet::new(),
            stats: Stats::default(),
            seen_reasons: HashSet::new(),
            root,
        }
    }

    pub fn log(mut self, f: Log) -> Self {
        self.log = f;
        self
    }
    pub fn progress(mut self, f: impl Fn(f64, &str) + 'a) -> Self {
        self.progress = Box::new(f);
        self
    }
    pub fn stop(mut self, s: Stop) -> Self {
        self.stop = s;
        self
    }
    pub fn on_mode_switch(mut self, f: impl Fn(&str) + 'a) -> Self {
        self.on_mode_switch = Box::new(f);
        self
    }
    pub fn browser(mut self, p: &'a dyn BrowserProvider) -> Self {
        self.provider = Some(p);
        self
    }

    // -- small utils -----------------------------------------------------
    fn say(&self, s: &str) {
        (self.log)(s)
    }

    fn cap(&self) -> usize {
        if self.win_names { 80 } else { 120 } // keep under Windows' 260-char path limit
    }

    fn name(&self, s: &str) -> String {
        sanitize(s, self.cap(), self.win_names)
    }

    /// A real file name (my own files): sanitized as is; a long one is cut before its extension.
    fn file_name(&self, title: &str) -> String {
        let (stem, ext) = naming::splitext(title, self.win_names);
        let ext_len = ext.chars().count();
        if stem.is_empty() || ext.is_empty() || ext_len > 16 {
            return self.name(title);
        }
        sanitize(stem, self.cap() - ext_len, self.win_names) + &self.name(ext)
    }

    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.root).unwrap_or(p).to_string_lossy().replace('\\', "/")
    }

    fn abs(&self, rel: &str) -> PathBuf {
        rel.split('/').fold(self.root.clone(), |p, c| p.join(c))
    }

    /// `name`, or `stem (2).ext`, `stem (3).ext`… if taken this run. `on_disk`: also skip names
    /// that exist on disk (files: never overwrite a file the manifest doesn't know).
    fn unique(&mut self, dir: &Path, name: &str, on_disk: bool) -> PathBuf {
        let (stem, suffix) = (py_stem(name).to_string(), py_suffix(name).to_string());
        let mut cand = dir.join(name);
        let mut n = 2;
        while self.taken.contains(&pkey(&cand)) || (on_disk && cand.exists()) {
            cand = dir.join(format!("{stem} ({n}){suffix}"));
            n += 1;
        }
        self.taken.insert(pkey(&cand));
        cand
    }

    fn take(&mut self, p: &Path) {
        self.taken.insert(pkey(p));
    }

    fn save_manifest(&self) -> Result<()> {
        if self.dry_run {
            return Ok(());
        }
        self.manifest.save().map_err(Error::Io)
    }

    /// files[key] as (path, the whole entry) if its path exists on disk.
    fn existing(&mut self, key: &str, fid: &str) -> Option<(PathBuf, Value)> {
        let e = self.manifest.entry("files", key, fid)?.clone();
        let p = self.abs(e.get("path")?.as_str()?);
        p.exists().then_some((p, e))
    }

    // -- top level -------------------------------------------------------
    pub fn run(&mut self, courses: &[Course]) -> Result<Stats> {
        if !MODES.contains(&self.mode.as_str()) {
            return Err(Error::Setup(format!(
                "Unknown download method “{}”. CLASSROOM_SYNC_MODE must be one of: {}.",
                self.mode,
                MODES.join(", ")
            )));
        }
        if !self.dry_run {
            std::fs::create_dir_all(&self.root)?;
        }
        let r = self.run_courses(courses);
        self.cdp = None; // also on Stop/errors: the debugging port must not outlive the sync
        let saved = self.save_manifest();
        r?;
        saved?;
        Ok(self.stats.clone())
    }

    fn run_courses(&mut self, courses: &[Course]) -> Result<()> {
        let labels = course_folder_names(courses);
        let n = courses.len().max(1) as f64;
        if self.mode == "auto" || self.mode == "api" {
            match google::drive_precheck(self.google) {
                Ok(()) => self.mode = "api".into(),
                Err(Error::DriveBlocked(m)) => {
                    if self.mode == "api" {
                        return Err(Error::DriveBlocked(m)); // chosen explicitly: no fallback
                    }
                    self.mode = self.fallback_mode()?;
                    (self.on_mode_switch)(&self.mode);
                }
                Err(e) => return Err(e),
            }
        }
        for (ci, course) in courses.iter().enumerate() {
            self.stop.check()?;
            let label = &labels[&course.id];
            self.say(&format!("\n=== {label} ==="));
            let course_dir = self.root.join(self.name(label));
            self.sync_course(course, &course_dir, ci as f64, n, label)?;
            self.save_manifest()?;
        }
        (self.progress)(1.0, "Done");
        Ok(())
    }

    /// Drive API blocked (EWU): the built-in Chromium browser (the default-browser mode is gone).
    fn fallback_mode(&mut self) -> Result<String> {
        let Some(p) = self.provider else {
            return Err(Error::NoBrowser("This build has no built-in browser.".into()));
        };
        if let Err(e) = p.find(&self.browser_path) {
            self.say("Your university blocks Drive for apps, and no Chromium-based browser is installed.");
            return Err(e);
        }
        self.ensure_cdp()?; // NotSignedIn until the user signs in via the app
        self.say("Your university blocks Drive for apps → downloading through the built-in browser instead.");
        Ok("chromium".into())
    }

    fn ensure_cdp(&mut self) -> Result<()> {
        if self.cdp.is_some() {
            return Ok(());
        }
        let p = self.provider.ok_or_else(|| Error::NoBrowser("This build has no built-in browser.".into()))?;
        let (name, exe) = p.find(&self.browser_path)?;
        self.say(&format!("  Starting {} (hidden): {exe}", py_title(&name)));
        if p.sandboxed(&exe) {
            self.say("  ! This is a snap/flatpak build: its sandbox may block the profile or download \
                      folders. Prefer the distribution's regular package, or set CLASSROOM_SYNC_BROWSER_PATH.");
        }
        let session = p.start(&exe, &self.stop)?;
        let signed_in = session.is_signed_in();
        self.cdp = Some(session); // closed in run()
        if !signed_in? {
            return Err(Error::NotSignedIn(NOT_SIGNED_IN.into()));
        }
        self.limiter = Some(Limiter::new(self.speed_limit));
        engine::prune(&self.parts, engine::KEEP_DAYS);
        Ok(())
    }

    fn fetch_ctx(&self) -> FetchCtx<'_> {
        FetchCtx {
            session: self.cdp.as_deref().expect("session started"),
            limiter: self.limiter.as_ref().expect("session started"),
            parts: &self.parts,
            connections: self.connections,
            stop: &self.stop,
            log: &self.log,
            export: &self.export,
            email: &self.email,
        }
    }

    fn sync_course(&mut self, course: &Course, course_dir: &Path, ci: f64, n: f64, label: &str) -> Result<()> {
        let cid = &course.id;
        let mut sections = vec![
            ("Materials", "courseWorkMaterials", "courseWorkMaterial", google::MATERIAL_FIELDS),
            ("Assignments", "courseWork", "courseWork", google::WORK_FIELDS),
        ];
        if self.announcements {
            sections.push(("Announcements", "announcements", "announcements", google::ANNOUNCEMENT_FIELDS));
        }
        let mut work: Vec<(PathBuf, Item, &str)> = Vec::new();
        for (folder, path, key, fields) in sections {
            let url = self.google.classroom(&format!("courses/{cid}/{path}"));
            let mut items: Vec<Item> = match self.google.list_all(&url, key, &[("fields", fields)]) {
                Ok(i) => i,
                Err(Error::Api(e)) => {
                    self.say(&format!("  ! couldn't list {} ({})", folder.to_lowercase(), e.status));
                    continue;
                }
                Err(e) => return Err(e),
            };
            items.sort_by(|a, b| a.creation_time.as_deref().unwrap_or("").cmp(b.creation_time.as_deref().unwrap_or("")));
            self.say(&format!("  {folder}: {}", items.len()));
            work.extend(items.into_iter().map(|it| (course_dir.join(folder), it, folder)));
        }

        let mut subs: HashMap<String, Submission> = HashMap::new(); // courseWorkId → my submission
        if self.submissions && work.iter().any(|w| w.2 == "Assignments") {
            let url = self.google.classroom(&format!("courses/{cid}/courseWork/-/studentSubmissions"));
            match self.google.list_all::<Submission>(&url, "studentSubmissions", &[("userId", "me"), ("fields", google::SUBMISSION_FIELDS)]) {
                Ok(list) => subs.extend(list.into_iter().map(|s| (s.course_work_id.clone(), s))),
                Err(Error::Api(e)) => self.say(&format!("  ! couldn't list my submissions ({})", e.status)),
                Err(e) => return Err(e),
            }
        }

        if self.mode == "chromium" && self.parallel > 1 && !self.dry_run {
            self.prefetch_cdp(&work)?;
        }
        let total = work.len().max(1) as f64;
        for (i, (parent, item, kind)) in work.iter().enumerate() {
            self.stop.check()?;
            (self.progress)((ci + i as f64 / total) / n, &format!("{label} — {}", title_of(item, kind)));
            let sub = if *kind == "Assignments" { subs.get(&item.id) } else { None };
            self.sync_item(parent, item, kind, sub)?;
        }
        Ok(())
    }

    // -- one post --------------------------------------------------------
    fn item_dir(&mut self, parent: &Path, item: &Item, kind: &str) -> PathBuf {
        if let Some(prev) = self.manifest.item_path(&item.id) {
            let p = self.abs(&prev);
            self.take(&p);
            return p;
        }
        let title = self.name(&title_of(item, kind));
        let name = if self.date_prefix {
            format!("{} {title}", local_date(parse_time(item.creation_time.as_deref())))
        } else {
            title
        };
        let p = self.unique(parent, &name, false);
        let rel = self.rel(&p);
        self.manifest.table("items").insert(item.id.clone(), Value::String(rel));
        p
    }

    fn sync_item(&mut self, parent: &Path, item: &Item, kind: &str, sub: Option<&Submission>) -> Result<()> {
        let title = title_of(item, kind);
        let item_dir = self.item_dir(parent, item, kind);
        self.say(&format!("  • {}", item_dir.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()));
        if !self.dry_run {
            std::fs::create_dir_all(&item_dir)?;
        }
        let mut links: Vec<(String, String)> = Vec::new();
        let when = parse_time(item.update_time.as_deref().or(item.creation_time.as_deref()));
        for m in &item.materials {
            self.stop.check()?;
            if let Some(df) = &m.drive_file {
                let df = df.file();
                let key = format!("{}:{}", item.id, df.id);
                let ok = if self.mode == "chromium" {
                    self.download_browser(df, &item_dir, &key, item.update_time.as_deref(), when, false)?
                } else {
                    self.download_api(&df.id, &item_dir, df.title.as_deref().unwrap_or(""), &format!("{}:", item.id), None, None, false)?
                };
                if !ok
                    && let Some(l) = &df.alternate_link {
                        links.push((format!("{} (open online)", df.title.as_deref().unwrap_or("Drive file")), l.clone()));
                    }
            } else {
                links.extend(links_of(m));
            }
        }
        let mine = match sub {
            Some(s) => self.sync_submission(&item_dir, item, s)?,
            None => Vec::new(),
        };
        if !self.dry_run {
            write_info(&item_dir, item, kind, &title, &links, &mine)?;
            set_mtime(&item_dir, parse_time(item.creation_time.as_deref()));
        }
        Ok(())
    }

    /// My own work for one assignment → "Turned in/" (with drafts: "Turned in/_not turned in yet/").
    /// Returns the "## My submission" lines for _info.md.
    fn sync_submission(&mut self, item_dir: &Path, item: &Item, sub: &Submission) -> Result<Vec<String>> {
        let state = sub_state(&sub.state);
        let turned_in = state.is_some();
        let mut dest = item_dir.join(SUBMITTED_DIR);
        if !turned_in {
            dest = dest.join(DRAFTS_DIR);
        }
        let fetch = turned_in || self.drafts;
        let stamp = sub.update_time.as_deref();
        let turned: Vec<&str> = sub
            .submission_history
            .iter()
            .filter_map(|h| h.state_history.as_ref())
            .filter(|s| s.state == "TURNED_IN")
            .filter_map(|s| s.state_timestamp.as_deref())
            .collect();
        let latest = turned.iter().copied().max_by_key(|t| parse_time(Some(t)));
        let when = parse_time(latest.or(stamp)); // file mtimes: when I turned it in

        let mut lines = vec![String::new(), "## My submission".into(), String::new(),
                             format!("- State: {}", state.unwrap_or("Not turned in"))];
        if turned_in && !turned.is_empty() {
            lines.push(format!("- Turned in: {}", local_minutes(when)));
        }
        if sub.late {
            lines.push("- Late".into());
        }
        if let Some(g) = sub.assigned_grade {
            let out_of = item.max_points.as_ref().and_then(|p| p.as_f64()).filter(|p| *p != 0.0)
                .map(|p| format!(" / {}", naming::fmt_g(p))).unwrap_or_default();
            lines.push(format!("- Grade: {}{out_of}", naming::fmt_g(g)));
        }
        if let Some(l) = &sub.alternate_link {
            lines.push(format!("- Open my submission: {l}"));
        }
        for a in [&sub.short_answer_submission, &sub.multiple_choice_submission] {
            if let Some(ans) = a.as_ref().and_then(|a| a.answer.as_deref()).filter(|a| !a.is_empty()) {
                lines.push(format!("- My answer: {ans}"));
            }
        }

        if fetch && !self.dry_run && dest.is_dir() {
            for e in std::fs::read_dir(&dest)?.flatten() {
                self.take(&e.path()); // an earlier submission's files are kept, never overwritten
            }
        }
        let mut files = Vec::new();
        let attachments = sub.assignment_submission.as_ref().map(|a| a.attachments.as_slice()).unwrap_or(&[]);
        for a in attachments {
            self.stop.check()?;
            let Some(df) = &a.drive_file else {
                files.extend(links_of(a).into_iter().map(|(t, u)| format!("[{t}]({u})")));
                continue;
            };
            let df = df.file();
            let prefix = format!("{}:sub:", item.id);
            let key = format!("{prefix}{}", df.id);
            let ok = fetch
                && if self.mode == "chromium" {
                    self.download_browser(df, &dest, &key, stamp, when, true)?
                } else {
                    self.download_api(&df.id, &dest, df.title.as_deref().unwrap_or(""), &prefix, stamp, Some(when), true)?
                };
            let got = if ok { self.manifest.table("files").get(&key).and_then(|e| e["path"].as_str()).map(String::from) } else { None };
            let local = got.and_then(|p| self.abs(&p).strip_prefix(item_dir).ok().map(|r| r.to_string_lossy().replace('\\', "/")));
            if let Some(rel) = local {
                files.push(rel);
            } else if ok || df.alternate_link.is_none() {
                files.push(df.title.clone().filter(|t| !t.is_empty()).unwrap_or_else(|| df.id.clone()));
            } else {
                let t = df.title.as_deref().filter(|t| !t.is_empty()).unwrap_or("Drive file");
                files.push(format!("[{t} (open online)]({})", df.alternate_link.as_deref().unwrap_or("")));
            }
        }
        if !files.is_empty() {
            lines.push("- Files in this submission:".into());
            lines.extend(files.into_iter().map(|f| format!("  - {f}")));
        }
        Ok(lines)
    }

    // -- Drive -----------------------------------------------------------
    /// API mode. Manifest key = prefix + file ID. My own files (mine): stamp = the submission's
    /// updateTime (kept unless it and the file both changed), when = the mtime (turn-in time).
    #[allow(clippy::too_many_arguments)]
    fn download_api(&mut self, file_id: &str, dest_dir: &Path, title: &str, prefix: &str,
                    stamp: Option<&str>, when: Option<DateTime<Utc>>, mine: bool) -> Result<bool> {
        let url = self.google.drive(&format!("files/{file_id}"));
        let meta: FileMeta = match self.google.get_json(&url, &[("supportsAllDrives", "true"), ("fields", google::FILE_FIELDS)]) {
            Ok(m) => m,
            Err(Error::Api(e)) => {
                self.say(&format!("    ! {}: {} {}", if title.is_empty() { "Drive file" } else { title }, e.status, e.reason));
                if self.seen_reasons.insert(e.reason.clone()) {
                    // explain each new kind of error once
                    self.say(&format!("      → {}", e.explain_drive().replace("\n\n", "\n      → ")));
                }
                self.stats.failed += 1;
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        if meta.mime_type == SHORTCUT_MIME {
            return match meta.shortcut_details.and_then(|s| s.target_id) {
                Some(t) => self.download_api(&t, dest_dir, "", prefix, stamp, when, mine),
                None => Ok(false),
            };
        }
        if meta.mime_type == FOLDER_MIME {
            return self.download_folder(&meta, dest_dir, prefix, stamp, when, mine);
        }

        let mut name = if mine { self.file_name(&meta.name) } else { self.name(&meta.name) };
        let (media_url, query): (String, Vec<(&str, &str)>) = if let Some((export_mime, ext)) = export_for(&self.export, &meta.mime_type) {
            if !name.to_lowercase().ends_with(ext) {
                name.push_str(ext);
            }
            (self.google.drive(&format!("files/{file_id}/export")), vec![("mimeType", export_mime)])
        } else if meta.mime_type.starts_with("application/vnd.google-apps.") {
            return Ok(false); // Forms, Sites, ... → link in _info.md
        } else {
            (url.clone(), vec![("alt", "media"), ("supportsAllDrives", "true")])
        };

        let key = format!("{prefix}{file_id}");
        let prev = self.existing(&key, file_id);
        if let Some((p, _)) = &prev {
            self.take(&p.clone());
        }
        // my own file moves on to another folder ("_not turned in yet" → "Turned in"): a new copy there
        let (dest, action) = match prev {
            Some((p, e)) if !mine || p.parent().is_some_and(|d| same_path(d, dest_dir)) => {
                let same_file = e.get("modifiedTime").and_then(Value::as_str) == Some(meta.modified_time.as_str());
                let same_sub = mine && e.get("itemUpdateTime").unwrap_or(&Value::Null) == &opt_json(stamp);
                if same_file || same_sub {
                    self.stats.unchanged += 1;
                    return Ok(true);
                }
                (p, Action::Updated)
            }
            _ => (self.unique(dest_dir, &name, true), Action::New),
        };

        let shown = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.say(&if mine { format!("    ↑ my file: {shown}") } else { format!("    ↓ {shown}") });
        if self.dry_run {
            return Ok(true);
        }
        let part = part_name(&dest);
        let got = (|| -> Result<()> {
            std::fs::create_dir_all(dest.parent().expect("in a folder"))?;
            let mut f = std::fs::File::create(&part)?;
            self.google.download(&media_url, &query, &mut f, &self.stop)?;
            drop(f);
            std::fs::rename(&part, &dest)?;
            Ok(())
        })();
        if let Err(e) = got {
            let _ = std::fs::remove_file(&part);
            let reason = match e {
                Error::Cancelled => return Err(Error::Cancelled),
                Error::Api(a) if a.status == 403 => "download disabled by the teacher".to_string(),
                Error::Api(a) => a.status.to_string(),
                e if e.is_setup() => return Err(e),
                e => e.to_string(),
            };
            self.say(&format!("    ! {}: {reason}", meta.name));
            self.stats.failed += 1;
            return Ok(false);
        }
        set_mtime(&dest, when.unwrap_or_else(|| parse_time(Some(&meta.modified_time))));
        let mut entry = json!({"path": self.rel(&dest), "modifiedTime": meta.modified_time});
        if mine {
            entry["itemUpdateTime"] = opt_json(stamp);
        }
        self.manifest.table("files").insert(key, entry);
        self.count(action, mine);
        Ok(true)
    }

    fn count(&mut self, action: Action, mine: bool) {
        match action {
            Action::New => self.stats.new += 1,
            Action::Updated => self.stats.updated += 1,
        }
        self.stats.submitted += u32::from(mine);
    }

    fn download_folder(&mut self, meta: &FileMeta, dest_dir: &Path, prefix: &str, stamp: Option<&str>,
                       when: Option<DateTime<Utc>>, mine: bool) -> Result<bool> {
        let folder = self.unique(dest_dir, &self.name(&meta.name), false);
        let q = format!("'{}' in parents and trashed = false", meta.id);
        let children: Vec<Value> = self.google.list_all(
            &self.google.drive("files"),
            "files",
            &[("q", &q), ("fields", "nextPageToken, files(id)"), ("supportsAllDrives", "true"), ("includeItemsFromAllDrives", "true")],
        )?;
        let mut ok = true;
        for c in children {
            let id = c["id"].as_str().unwrap_or("").to_string();
            ok &= self.download_api(&id, &folder, "", prefix, stamp, when, mine)?;
        }
        Ok(ok)
    }

    /// 'unchanged' / 'failed' when a browser-mode file must not be fetched again.
    /// stamp: the post's (or my submission's) updateTime.
    fn browser_skip(&mut self, key: &str, fid: &str, stamp: Option<&str>, mine: bool) -> Option<&'static str> {
        let stamp_v = opt_json(stamp);
        let root = self.root.clone();
        if let Some(Value::Object(prev)) = self.manifest.entry("files", key, fid) {
            let exists = prev.get("path").and_then(Value::as_str)
                .is_some_and(|p| p.split('/').fold(root.clone(), |a, c| a.join(c)).exists());
            if exists {
                // an older build may hold the other post's time: no refetch for that
                if prev.remove("migrated").is_some_and(|m| m == true) && prev.contains_key("itemUpdateTime") {
                    prev.insert("itemUpdateTime".into(), stamp_v.clone());
                }
                if prev.get("itemUpdateTime").unwrap_or(&Value::Null) == &stamp_v || prev.contains_key("modifiedTime") {
                    return Some("unchanged");
                }
            }
        }
        let failed_before = self.manifest.entry("failed", key, fid).cloned();
        // missing failed_at: an older build's failure, retried now
        let failed_at = self.manifest.entry("failed_at", key, fid).and_then(|v| v.as_f64()).unwrap_or(0.0);
        // my own files: a 404 / no access won't clear by itself, so only a changed submission retries
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        if failed_before.is_some_and(|f| f == stamp_v) && (mine || now - failed_at < RETRY_FAILED_AFTER) {
            return Some("failed");
        }
        None
    }

    /// CLASSROOM_SYNC_BROWSER_PARALLEL > 1: download a course's new files concurrently
    /// (one tab each in the same session); download_browser then files them in order.
    fn prefetch_cdp(&mut self, work: &[(PathBuf, Item, &str)]) -> Result<()> {
        let mut jobs: Vec<(String, String, String)> = Vec::new(); // (manifest key, url, file ID)
        for (_, item, _) in work {
            for m in &item.materials {
                let Some(df) = m.drive_file.as_ref().map(DriveFile::file) else { continue };
                let Some(url) = browser_download_url(df, &self.export, &self.email) else { continue };
                let key = format!("{}:{}", item.id, df.id);
                // a file in two posts is fetched once here (same part file)
                if jobs.iter().all(|j| j.2 != df.id) && self.browser_skip(&key, &df.id, item.update_time.as_deref(), false).is_none() {
                    jobs.retain(|j| j.0 != key);
                    jobs.push((key, url, df.id.clone()));
                }
            }
        }
        if jobs.is_empty() {
            return Ok(());
        }
        self.ensure_cdp()?; // started once, before the threads share it
        self.say(&format!("  Downloading {} file(s), {} at a time…", jobs.len(), self.parallel));
        let queue = Mutex::new(jobs.iter().collect::<VecDeque<_>>());
        let results: Mutex<HashMap<String, Result<Got>>> = Mutex::new(HashMap::new());
        let fatal = AtomicBool::new(false);
        {
            let ctx = self.fetch_ctx();
            std::thread::scope(|s| {
                for _ in 0..self.parallel {
                    s.spawn(|| {
                        while !fatal.load(Ordering::SeqCst) {
                            let Some((key, url, fid)) = queue.lock().expect("queue").pop_front() else { break };
                            let r = fetch_chromium(&ctx, url, fid);
                            if r.as_ref().is_err_and(Error::is_fatal) {
                                fatal.store(true, Ordering::SeqCst);
                            }
                            results.lock().expect("results").insert(key.clone(), r);
                        }
                    });
                }
            });
        }
        let mut results = results.into_inner().expect("results");
        for (key, _, _) in &jobs {
            match results.remove(key) {
                Some(Err(e)) if e.is_fatal() => return Err(e),
                Some(r) => {
                    self.prefetched.insert(key.clone(), r); // errors are reported when the file's turn comes
                }
                None => {} // not started (Stop or a fatal error elsewhere)
            }
        }
        Ok(())
    }

    /// Browser (chromium) mode: fetch through the built-in browser. A teacher's file is named after
    /// the Classroom title; mine keep their real name. stamp: the post's (or my submission's)
    /// updateTime, when: the file's mtime. key: the manifest key.
    fn download_browser(&mut self, df: &DriveFile, item_dir: &Path, key: &str, stamp: Option<&str>,
                        when: DateTime<Utc>, mine: bool) -> Result<bool> {
        let Some(url) = browser_download_url(df, &self.export, &self.email) else { return Ok(false) };
        let fid = df.id.as_str();
        let mut title = df.title.clone().filter(|t| !t.is_empty()).unwrap_or_else(|| fid.to_string());
        let prev = self.existing(key, fid);
        if let Some((p, _)) = &prev {
            self.take(&p.clone());
        }
        match self.browser_skip(key, fid, stamp, mine) {
            Some("unchanged") => {
                self.stats.unchanged += 1;
                return Ok(true);
            }
            Some(_) => {
                self.say(&format!("    – {title}: skipped (didn't download last time; tried again {}",
                                  if mine { "when you change your submission)" } else { "a day later, or sooner if the post changes)" }));
                self.stats.failed += 1;
                return Ok(false);
            }
            None => {}
        }
        if self.dry_run {
            self.say(&if mine { format!("    ↑ my file: {title}") } else { format!("    ↓ {title}  ({})", self.mode) });
            return Ok(true);
        }

        let (mut why, mut resume) = (String::new(), false);
        let got = match self.prefetched.remove(key) {
            Some(r) => r,
            None => self.ensure_cdp().and_then(|_| fetch_chromium(&self.fetch_ctx(), &url, fid)),
        };
        let got = match got {
            Ok(g) => g,
            Err(e) if e.is_fatal() => return Err(e),
            Err(Error::Refused(m)) => {
                why = format!("Google refused: {m}"); // Google said no: its reason
                None
            }
            Err(e) => {
                // network trouble: finished pieces are kept for the next sync
                why = format!("{e} (continues next sync)");
                resume = true;
                None
            }
        };
        // fix: a Google sign-in or error page is never filed as the requested file
        let got = match got {
            Some((f, fname)) if looks_like_html(&f) && !is_html_name(&title) && !is_html_name(&fname) => {
                let _ = std::fs::remove_file(&f);
                why = "Google sent a web page instead of the file (sign-in or error page)".into();
                None
            }
            g => g,
        };
        let Some((f, fname)) = got else {
            self.stats.failed += 1;
            if !resume {
                self.manifest.table("failed").insert(key.into(), opt_json(stamp));
                self.manifest.table("failed_at").insert(key.into(), json!(unix_now()));
            }
            if !why.is_empty() {
                // an answer, just not the file: says nothing about the browser setup
                self.say(&format!("    ! {title}: {why}"));
                return Ok(false);
            }
            self.browser_fail_streak += 1;
            self.say(&format!("    ! {title}: no download arrived (teacher disabled downloads, no access, \
                               or the browser isn't signed in)"));
            if self.browser_ok == 0 && self.browser_fail_streak >= 3 {
                let as_email = if self.email.is_empty() { String::new() } else { format!(" as {}", self.email) };
                return Err(Error::Setup(format!(
                    "Nothing downloaded through the built-in browser for 3 files in a row.\n\n\
                     Click “Sign in to Google for downloads…”, sign in{as_email}, close that window, then Sync again."
                )));
            }
            return Ok(false);
        };
        self.browser_ok += 1;
        self.browser_fail_streak = 0;
        self.manifest.table("failed").remove(key);
        self.manifest.table("failed_at").remove(key);

        if df.title.as_deref().is_none_or(str::is_empty) && !fname.is_empty() {
            title = fname.clone(); // Classroom gave only the ID: use the file's own name
        }
        let mut name = if mine { self.file_name(&title) } else { self.name(&title) };
        let (ext, have) = (py_suffix(&fname).to_string(), py_suffix(&name).to_string());
        // Google Docs titles have no extension. My own files' titles are real file names ("main.cpp"):
        // an extension is added only if there is none, or to a Docs export.
        if have.to_lowercase() != ext.to_lowercase() && (!mine || have.is_empty() || !url.starts_with(DRIVE_FILE_URL)) {
            name.push_str(&ext);
        }
        if ext.is_empty() && have.is_empty() {
            name.push_str(sniff_ext(&f)); // fix: neither the title nor the server named a type
        }
        let (dest, action) = match prev {
            Some((p, _)) if !mine || p.parent().is_some_and(|d| same_path(d, item_dir)) => (p, Action::Updated),
            _ => (self.unique(item_dir, &name, true), Action::New), // (mine: a draft now turned in gets a new copy)
        };
        place(&f, &dest)?;
        set_mtime(&dest, when);
        let shown = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.say(&if mine { format!("    ↑ my file: {shown}") } else { format!("    ↓ {shown}  ({})", self.mode) });
        let entry = json!({"path": self.rel(&dest), "itemUpdateTime": opt_json(stamp)});
        self.manifest.table("files").insert(key.into(), entry);
        self.count(action, mine);
        Ok(true)
    }
}

/// Chromium mode → (file, name) or None. A Drive file comes in resumable pieces over several
/// connections (download engine); a Docs export as one browser download. Err(Refused) with Google's reason.
fn fetch_chromium(ctx: &FetchCtx, url: &str, fid: &str) -> Result<Got> {
    let first = (|| {
        if url.starts_with(DRIVE_FILE_URL) {
            let fetch = |u: &str, s: u64, e: u64| ctx.session.fetch(u, s, e, ctx.stop);
            let o = Download { connections: ctx.connections, limiter: ctx.limiter, stop: ctx.stop, log: ctx.log, piece: engine::PIECE };
            if let Some(got) = engine::download(&fetch, url, fid, ctx.parts, o)? {
                return Ok(Some(got));
            }
        }
        ctx.session.download(url, ctx.stop)
    })();
    match first {
        Err(Error::Refused(m)) if url.starts_with(DRIVE_FILE_URL) => {
            // A bare Drive link may hide a Google Doc (Drive's file host refuses Docs):
            // drive.google.com/open leads a Doc to its editor, whose export we can download.
            let au = if ctx.email.is_empty() { String::new() } else { format!("&authuser={}", quote(ctx.email)) };
            let doc = ctx.session.resolve(&format!("https://drive.google.com/open?id={fid}{au}"))?;
            match browser_download_url(&DriveFile::new(fid, None, Some(&doc)), ctx.export, ctx.email) {
                Some(export) if !export.starts_with(DRIVE_FILE_URL) => ctx.session.download(&export, ctx.stop),
                _ => Err(Error::Refused(m)),
            }
        }
        r => r,
    }
}

fn opt_json(s: Option<&str>) -> Value {
    s.map_or(Value::Null, |s| Value::String(s.into()))
}

fn unix_now() -> i64 {
    Utc::now().timestamp()
}

fn part_name(dest: &Path) -> PathBuf {
    let mut n = dest.file_name().unwrap_or_default().to_os_string();
    n.push(".part");
    dest.with_file_name(n)
}

/// Move a finished download into place, replacing `dest` atomically (never delete the old copy
/// first). Works across drives: staging is on C:, the output may be on O:.
fn place(src: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest.parent().expect("in a folder"))?;
    if std::fs::rename(src, dest).is_ok() {
        return Ok(());
    }
    let part = part_name(dest);
    std::fs::copy(src, &part)?;
    std::fs::rename(&part, dest)?;
    let _ = std::fs::remove_file(src);
    Ok(())
}

fn first_bytes(p: &Path, n: usize) -> Vec<u8> {
    use std::io::Read;
    let mut buf = Vec::with_capacity(n);
    if let Ok(f) = std::fs::File::open(p) {
        let _ = f.take(n as u64).read_to_end(&mut buf);
    }
    buf
}

/// An HTML page (sign-in, error) rather than a file?
pub fn looks_like_html(p: &Path) -> bool {
    let b = first_bytes(p, 512);
    let b = b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b);
    let start = b.iter().position(|c| !c.is_ascii_whitespace()).unwrap_or(b.len());
    let head = b[start..].to_ascii_lowercase();
    head.starts_with(b"<!doctype html") || head.starts_with(b"<html")
}

fn is_html_name(n: &str) -> bool {
    let s = py_suffix(n).to_lowercase();
    s == ".html" || s == ".htm"
}

/// An extension from the file's first bytes, for a file nobody named a type for ("" if unknown).
pub fn sniff_ext(p: &Path) -> &'static str {
    let b = first_bytes(p, 64 * 1024);
    let has = |needle: &[u8]| b.windows(needle.len()).any(|w| w == needle);
    if b.starts_with(b"%PDF") {
        ".pdf"
    } else if b.starts_with(b"PK\x03\x04") {
        if has(b"word/") {
            ".docx"
        } else if has(b"ppt/") {
            ".pptx"
        } else if has(b"xl/") {
            ".xlsx"
        } else {
            ".zip"
        }
    } else if b.starts_with(b"\x89PNG") {
        ".png"
    } else if b.starts_with(b"\xFF\xD8\xFF") {
        ".jpg"
    } else if b.starts_with(b"GIF8") {
        ".gif"
    } else if b.len() > 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        ".webp"
    } else if b.len() > 12 && &b[4..8] == b"ftyp" {
        if &b[8..11] == b"M4A" { ".m4a" } else { ".mp4" }
    } else if b.starts_with(b"\xD0\xCF\x11\xE0") {
        "" // old Office (doc/xls/ppt): can't tell which
    } else if b.starts_with(b"Rar!") {
        ".rar"
    } else if b.starts_with(b"7z\xBC\xAF") {
        ".7z"
    } else {
        ""
    }
}

/// Folder title of a post. Announcements: the first line of the text (max 60 chars).
pub fn title_of(item: &Item, kind: &str) -> String {
    if kind == "Announcements" {
        let text = item.text.as_deref().filter(|t| !t.is_empty()).unwrap_or("Announcement");
        let first = py_strip(text)
            .split(['\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}'])
            .next()
            .unwrap_or("");
        // fix: whitespace-only text crashed the Python app (IndexError)
        return if first.is_empty() { "Announcement".into() } else { first.chars().take(60).collect() };
    }
    item.title.clone().filter(|t| !t.is_empty()).unwrap_or_else(|| "untitled".into())
}

/// A non-Drive attachment as (title, url). Submissions spell it youTubeVideo, materials youtubeVideo.
pub fn links_of(m: &Attachment) -> Vec<(String, String)> {
    if let Some(yt) = m.youtube_video.as_ref().or(m.you_tube_video.as_ref()) {
        return vec![(format!("YouTube: {}", yt.title.as_deref().unwrap_or("")), yt.alternate_link.clone().unwrap_or_default())];
    }
    if let Some(l) = &m.link {
        let url = l.url.clone().unwrap_or_default();
        return vec![(l.title.clone().filter(|t| !t.is_empty()).unwrap_or_else(|| url.clone()), url)];
    }
    if let Some(f) = &m.form {
        return vec![(format!("Form: {}", f.title.as_deref().unwrap_or("")), f.form_url.clone().unwrap_or_default())];
    }
    Vec::new()
}

/// `_info.md`, rewritten only when its content changed.
fn write_info(item_dir: &Path, item: &Item, kind: &str, title: &str, links: &[(String, String)], mine: &[String]) -> Result<()> {
    let created = parse_time(item.creation_time.as_deref());
    let mut lines = vec![format!("# {title}"), String::new(), format!("- Posted: {}", local_minutes(created))];
    if let Some(d) = &item.due_date {
        let t = item.due_time.clone().unwrap_or_default();
        if let Some(due) = Utc.with_ymd_and_hms(d.year, d.month, d.day, t.hours, t.minutes, 0).single() {
            lines.push(format!("- Due: {}", local_minutes(due)));
        }
    }
    if let Some(p) = item.max_points.as_ref().filter(|p| p.as_f64() != Some(0.0)) {
        lines.push(format!("- Points: {p}"));
    }
    if let Some(l) = &item.alternate_link {
        lines.push(format!("- Open in Classroom: {l}"));
    }
    let body = item.description.as_deref().filter(|d| !d.is_empty())
        .or(if kind == "Announcements" { item.text.as_deref() } else { None })
        .unwrap_or("");
    if !body.is_empty() {
        lines.extend([String::new(), "## Description".into(), String::new(), py_strip(body).to_string()]);
    }
    if !links.is_empty() {
        lines.extend([String::new(), "## Links".into(), String::new()]);
        lines.extend(links.iter().map(|(t, u)| format!("- [{t}]({u})")));
    }
    lines.extend(mine.iter().cloned());
    let content = lines.join("\n") + "\n";
    let info = item_dir.join("_info.md");
    // Python's read_text/write_text: universal newlines in, the platform's newline out (CRLF on Windows)
    let old = std::fs::read_to_string(&info).ok().map(|t| t.replace("\r\n", "\n").replace('\r', "\n"));
    if old.as_deref() != Some(content.as_str()) {
        std::fs::write(&info, if cfg!(windows) { content.replace('\n', "\r\n") } else { content })?;
    }
    set_mtime(&info, created);
    Ok(())
}
