//! Syncer tests with fakes (no Google, no real browser). Port of legacy-python/tests/test_sync.py
//! (API and chromium modes, the DriveBlocked fallback, env vars, my turned-in work, manifest
//! migration) plus the Rust port's bug fixes. A local tiny_http server plays Classroom + Drive;
//! a fake BrowserProvider plays the built-in browser.

use classroom_core::auth::Session;
use classroom_core::engine::Answer;
use classroom_core::google::{Course, Endpoints, Google, agent};
use classroom_core::naming::{parse_time, sanitize};
use classroom_core::sync::{Browser, BrowserProvider, Got};
use classroom_core::{Error, Log, Options, Result, Stats, Stop, Syncer};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, UNIX_EPOCH};

const EMAIL: &str = "student@ewu.edu.bd";
const BRAVE_EXE: &str = "C:/Program Files/BraveSoftware/Brave-Browser/Application/brave.exe";
const TURNED: &str = "2026-03-10T10:00:00Z";
const DP: &str = "Assignment 1: Dynamic Programming";

static LOCK: Mutex<()> = Mutex::new(()); // env vars and %APPDATA% are process-wide

fn w(name: &str) -> String {
    sanitize(name, 80, cfg!(windows))
}
fn c() -> String {
    w("CSE 246: Algorithms")
}
fn course() -> Course {
    Course { id: "c1".into(), name: "CSE 246: Algorithms".into(), section: Some("1".into()), course_state: None }
}

fn drive_file(fid: &str, title: &str, link: &str) -> Value {
    json!({"driveFile": {"driveFile": {"id": fid, "title": title, "alternateLink": link}}})
}
fn sub_file(fid: &str, title: &str, link: Option<&str>) -> Value {
    json!({"driveFile": {"id": fid, "title": title,
                         "alternateLink": link.map(String::from).unwrap_or(format!("https://drive.google.com/file/d/{fid}/view"))}})
}
fn turned_in_at(ts: &str) -> Value {
    json!({"stateHistory": {"state": "TURNED_IN", "stateTimestamp": ts}})
}

fn materials() -> Vec<Value> {
    // listed newest first on purpose: the Syncer sorts by creationTime
    vec![
        json!({"id": "m2", "title": "Lecture 2: Trees?", "creationTime": "2026-09-10T08:00:00Z", "updateTime": "2026-09-10T08:00:00Z",
               "materials": [drive_file("f2", "Slides", "https://docs.google.com/presentation/d/f2/edit")]}),
        json!({"id": "m1", "title": "Lecture 1", "creationTime": "2026-09-01T08:00:00Z", "updateTime": "2026-09-01T08:00:00Z",
               "materials": [drive_file("f1", "notes.pdf", "https://drive.google.com/file/d/f1/view"),
                             drive_file("locked", "Exam key.pdf", "https://drive.google.com/file/d/locked/view"),
                             {"form": {"title": "Quiz", "formUrl": "https://docs.google.com/forms/d/q/viewform"}},
                             {"youtubeVideo": {"title": "Intro", "alternateLink": "https://youtu.be/x"}}]}),
    ]
}
fn work() -> Vec<Value> {
    vec![json!({"id": "w1", "title": "Lab 1", "creationTime": "2026-09-05T08:00:00Z", "updateTime": "2026-09-05T09:00:00Z",
                "dueDate": {"year": 2026, "month": 9, "day": 12}, "maxPoints": 10,
                "materials": [drive_file("f3", "Lab sheet", "https://docs.google.com/document/d/f3/edit")]})]
}
fn sub_materials() -> Vec<Value> {
    // f1 (notes.pdf) is a material of two posts AND one of my turned-in files
    let mut m = materials();
    m.push(json!({"id": "m3", "title": "Lecture 1 again", "creationTime": "2026-09-15T08:00:00Z", "updateTime": "2026-09-15T08:00:00Z",
                  "materials": [drive_file("f1", "notes.pdf", "https://drive.google.com/file/d/f1/view")]}));
    m
}
fn sub_work() -> Vec<Value> {
    let mut v = work();
    v.push(json!({"id": "w2", "title": DP, "creationTime": "2026-03-06T08:00:00Z", "updateTime": "2026-03-06T08:00:00Z",
                  "maxPoints": 10, "materials": [drive_file("t1", "Assignment 1-DP.docx", "https://drive.google.com/file/d/t1/view")]}));
    v.push(json!({"id": "w3", "title": "Quiz 1", "creationTime": "2026-03-07T08:00:00Z", "updateTime": "2026-03-07T08:00:00Z", "maxPoints": 10}));
    v.push(json!({"id": "w4", "title": "Lab 2", "creationTime": "2026-03-08T08:00:00Z", "updateTime": "2026-03-08T08:00:00Z"}));
    v
}
fn subs() -> Vec<Value> {
    vec![
        json!({"courseWorkId": "w2", "state": "TURNED_IN", "late": true, "updateTime": "2026-03-10T10:00:05Z",
               "alternateLink": "https://classroom.google.com/c/x/a/w2/submissions/me",
               "submissionHistory": [{"stateHistory": {"state": "CREATED", "stateTimestamp": "2026-03-06T09:00:00Z"}},
                                     turned_in_at("2026-03-09T10:00:00Z"),
                                     {"stateHistory": {"state": "RECLAIMED_BY_STUDENT", "stateTimestamp": "2026-03-09T11:00:00Z"}},
                                     turned_in_at(TURNED)],
               "assignmentSubmission": {"attachments": [
                   sub_file("s1", "main.cpp", None), sub_file("s2", "lab3.zip", None),
                   sub_file("s3", "Report draft", Some("https://docs.google.com/document/d/s3/edit")),
                   sub_file("f1", "notes.pdf", None),
                   {"link": {"url": "https://github.com/me/dp", "title": "My repo"}}]}}),
        json!({"courseWorkId": "w3", "state": "RETURNED", "assignedGrade": 8, "updateTime": "2026-03-12T10:00:00Z",
               "submissionHistory": [turned_in_at("2026-03-07T09:00:00Z")], "shortAnswerSubmission": {"answer": "O(n log n)"}}),
        json!({"courseWorkId": "w4", "state": "CREATED", "updateTime": "2026-03-08T09:00:00Z",
               "assignmentSubmission": {"attachments": [sub_file("s4", "draft.py", None)]}}),
    ]
}

fn expected() -> BTreeSet<String> {
    let c = c();
    [
        format!("{c}/Materials/2026-09-01 Lecture 1/notes.pdf"),
        format!("{c}/Materials/2026-09-10 {}/Slides.pptx", w("Lecture 2: Trees?")),
        format!("{c}/Assignments/2026-09-05 Lab 1/Lab sheet.docx"),
    ]
    .into()
}
fn dp_dir() -> String {
    format!("{}/Assignments/2026-03-06 {}", c(), w(DP))
}
fn sub_expected() -> BTreeSet<String> {
    let mut e = expected();
    let dp = dp_dir();
    e.extend([
        format!("{}/Materials/2026-09-15 Lecture 1 again/notes.pdf", c()),
        format!("{dp}/Assignment 1-DP.docx"),
        format!("{dp}/Turned in/main.cpp"),
        format!("{dp}/Turned in/lab3.zip"),
        format!("{dp}/Turned in/Report draft.docx"),
        format!("{dp}/Turned in/notes.pdf"),
    ]);
    e
}

// ── fake Classroom + Drive ──────────────────────────────────────────────

struct Data {
    materials: Vec<Value>,
    work: Vec<Value>,
    announcements: Vec<Value>,
    sub_pages: Vec<Vec<Value>>,
    sub_calls: Vec<String>,
    blocked: bool,
    about_calls: u32,
}

fn meta(fid: &str) -> Option<Value> {
    let (name, mime, time) = match fid {
        "f1" => ("notes.pdf", "application/pdf", "2026-09-01T07:00:00Z"),
        "f2" => ("Slides", "application/vnd.google-apps.presentation", "2026-09-10T07:00:00Z"),
        "f3" => ("Lab sheet", "application/vnd.google-apps.document", "2026-09-05T07:00:00Z"),
        "t1" => ("Assignment 1-DP.docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document", "2026-03-09T07:00:00Z"),
        "s1" | "s5" => ("main.cpp", "text/x-c++src", "2026-03-09T07:00:00Z"),
        "s2" => ("lab3.zip", "application/zip", "2026-03-09T07:00:00Z"),
        "s3" => ("Report draft", "application/vnd.google-apps.document", "2026-03-09T07:00:00Z"),
        "s4" => ("draft.py", "text/x-python", "2026-03-09T07:00:00Z"),
        _ => return None,
    };
    Some(json!({"id": fid, "name": name, "mimeType": mime, "modifiedTime": time}))
}

fn api_error(status: u16, reason: &str, message: &str) -> (u16, Vec<u8>) {
    (status, json!({"error": {"code": status, "message": message, "errors": [{"reason": reason, "message": message}]}}).to_string().into_bytes())
}

fn handle(d: &Mutex<Data>, url: &str) -> (u16, Vec<u8>) {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let q: HashMap<&str, &str> = query.split('&').filter_map(|p| p.split_once('=')).collect();
    let mut d = d.lock().unwrap();
    let ok = |v: Value| (200, v.to_string().into_bytes());
    match path {
        "/classroom/courses" => ok(json!({"courses": [{"id": "c1", "name": "CSE 246: Algorithms", "section": "1"}]})),
        "/classroom/courses/c1/courseWorkMaterials" => ok(json!({"courseWorkMaterial": d.materials})),
        "/classroom/courses/c1/courseWork" => ok(json!({"courseWork": d.work})),
        "/classroom/courses/c1/announcements" => ok(json!({"announcements": d.announcements})),
        "/classroom/courses/c1/courseWork/-/studentSubmissions" => {
            d.sub_calls.push(query.to_string());
            let i: usize = q.get("pageToken").and_then(|t| t.parse().ok()).unwrap_or(0);
            let page = d.sub_pages.get(i).cloned().unwrap_or_default();
            let mut v = json!({"studentSubmissions": page});
            if i + 1 < d.sub_pages.len() {
                v["nextPageToken"] = json!((i + 1).to_string());
            }
            ok(v)
        }
        "/drive/about" => {
            d.about_calls += 1;
            if d.blocked {
                api_error(403, "domainPolicy", "The domain administrators have disabled Drive apps.")
            } else {
                ok(json!({"user": {"emailAddress": EMAIL}}))
            }
        }
        "/userinfo" => ok(json!({"email": EMAIL})),
        p if p.starts_with("/drive/files/") => {
            let rest = &p["/drive/files/".len()..];
            if let Some(fid) = rest.strip_suffix("/export") {
                return (200, format!("exported {fid}").into_bytes());
            }
            if q.get("alt") == Some(&"media") {
                return (200, format!("binary {rest}").into_bytes());
            }
            match meta(rest) {
                Some(m) => ok(m),
                None => api_error(403, "insufficientFilePermissions", "no access"),
            }
        }
        _ => (404, b"not found".to_vec()),
    }
}

struct Fake {
    data: Arc<Mutex<Data>>,
    server: Arc<tiny_http::Server>,
    base: String,
}

impl Fake {
    fn start() -> Fake {
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let base = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let data = Arc::new(Mutex::new(Data {
            materials: materials(),
            work: work(),
            announcements: vec![],
            sub_pages: vec![],
            sub_calls: vec![],
            blocked: true,
            about_calls: 0,
        }));
        let (s, d) = (server.clone(), data.clone());
        std::thread::spawn(move || {
            while let Ok(req) = s.recv() {
                let (status, body) = handle(&d, req.url());
                let _ = req.respond(tiny_http::Response::from_data(body).with_status_code(status));
            }
        });
        Fake { data, server, base }
    }

    fn google(&self) -> Google {
        Google::with_endpoints(
            Session::with_access_token("test-token", agent()),
            Endpoints {
                classroom: format!("{}/classroom/", self.base),
                drive: format!("{}/drive/", self.base),
                userinfo: format!("{}/userinfo", self.base),
            },
        )
    }

    fn d(&self) -> std::sync::MutexGuard<'_, Data> {
        self.data.lock().unwrap()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.server.unblock();
    }
}

// ── fake built-in browser ────────────────────────────────────────────────

#[derive(Default)]
struct Sess {
    exe: String,
    urls: Mutex<Vec<String>>,
    closed: AtomicBool,
}

struct Prov {
    instances: Mutex<Vec<Arc<Sess>>>,
    signed_in: AtomicBool,
    filenames: Mutex<HashMap<String, String>>, // what a browser saves
    contents: Mutex<HashMap<String, Vec<u8>>>, // default: b"edge <fid>"
    refused: Mutex<HashMap<String, String>>,   // Drive file ID → the error page Google shows instead
    found: Mutex<Result<(String, String)>>,
    asked: Mutex<Vec<String>>,
    stop_on_download: Mutex<Option<Stop>>,
}

impl Prov {
    fn new() -> Arc<Prov> {
        let names = [("f1", "notes.pdf"), ("f2", "Slides.pptx"), ("f3", "Lab sheet.docx"), ("t1", "Assignment 1-DP.docx"),
                     ("s1", "main.cpp"), ("s2", "lab3.zip"), ("s3", "Report draft.docx"), ("s4", "draft.py"), ("s5", "main.cpp")];
        Arc::new(Prov {
            instances: Mutex::new(vec![]),
            signed_in: AtomicBool::new(true),
            filenames: Mutex::new(names.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()),
            contents: Mutex::new(HashMap::new()),
            refused: Mutex::new(HashMap::new()),
            found: Mutex::new(Ok(("brave".into(), BRAVE_EXE.into()))),
            asked: Mutex::new(vec![]),
            stop_on_download: Mutex::new(None),
        })
    }
    fn n(&self) -> usize {
        self.instances.lock().unwrap().len()
    }
    fn last(&self) -> Arc<Sess> {
        self.instances.lock().unwrap().last().cloned().expect("a browser was started")
    }
    fn bytes(&self, fid: &str) -> Vec<u8> {
        self.contents.lock().unwrap().get(fid).cloned().unwrap_or_else(|| format!("edge {fid}").into_bytes())
    }
}

struct P(Arc<Prov>);

fn fid_of(url: &str) -> String {
    let i = url.find("/d/").map(|i| i + 3).or_else(|| url.find("id=").map(|i| i + 3)).unwrap_or(0);
    url[i..].chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-').collect()
}

struct FakeBrowser {
    s: Arc<Sess>,
    p: Arc<Prov>,
}

impl Drop for FakeBrowser {
    fn drop(&mut self) {
        self.s.closed.store(true, Ordering::SeqCst);
    }
}

impl Browser for FakeBrowser {
    fn download(&self, url: &str, _stop: &Stop) -> Result<Got> {
        self.s.urls.lock().unwrap().push(url.into());
        if let Some(stop) = self.p.stop_on_download.lock().unwrap().as_ref() {
            stop.set();
        }
        let fid = fid_of(url);
        let Some(name) = self.p.filenames.lock().unwrap().get(&fid).cloned() else { return Ok(None) };
        std::thread::sleep(Duration::from_millis(50));
        let staging = classroom_core::paths::config_dir().join("fake-staging");
        std::fs::create_dir_all(&staging).unwrap();
        let p = staging.join(format!("guid-{fid}"));
        std::fs::write(&p, self.p.bytes(&fid)).unwrap();
        Ok(Some((p, name)))
    }

    fn fetch(&self, url: &str, start: u64, end: u64, _stop: &Stop) -> Result<Answer> {
        if start == 0 {
            self.s.urls.lock().unwrap().push(url.into());
        }
        let fid = fid_of(url);
        if let Some(err) = self.p.refused.lock().unwrap().get(&fid) {
            return Ok(Answer { status: 200, error: Some(err.clone()), ..Default::default() });
        }
        let Some(name) = self.p.filenames.lock().unwrap().get(&fid).cloned() else {
            return Ok(Answer::default()); // no answer: the Syncer falls back to a browser download
        };
        let data = self.p.bytes(&fid);
        let end = end.min(data.len() as u64 - 1);
        Ok(Answer {
            status: 206,
            url: url.into(),
            range: format!("bytes {start}-{end}/{}", data.len()),
            etag: "\"1\"".into(),
            disposition: format!("attachment; filename=\"{name}\""),
            data: Some(data[start as usize..=end as usize].to_vec()),
            ..Default::default()
        })
    }

    fn resolve(&self, url: &str) -> Result<String> {
        Ok(url.into())
    }

    fn is_signed_in(&self) -> Result<bool> {
        Ok(self.p.signed_in.load(Ordering::SeqCst))
    }
}

impl BrowserProvider for P {
    fn find(&self, preferred: &str) -> Result<(String, String)> {
        self.0.asked.lock().unwrap().push(preferred.into());
        match &*self.0.found.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(Error::NoBrowser(e.to_string())),
        }
    }
    fn sandboxed(&self, exe: &str) -> bool {
        exe.contains("/snap/")
    }
    fn start(&self, exe: &str, _stop: &Stop) -> Result<Box<dyn Browser>> {
        let s = Arc::new(Sess { exe: exe.into(), ..Default::default() });
        self.0.instances.lock().unwrap().push(s.clone());
        Ok(Box::new(FakeBrowser { s, p: self.0.clone() }))
    }
}

// ── harness ──────────────────────────────────────────────────────────────

struct T {
    _g: MutexGuard<'static, ()>,
    fake: Fake,
    g: Google,
    p: P,
    root: PathBuf,
    logs: Arc<Mutex<Vec<String>>>,
    switched: Arc<Mutex<Vec<String>>>,
}

fn tmp() -> PathBuf {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).unwrap();
    let d = std::env::temp_dir().join(format!("cs-sync-test-{}", u64::from_le_bytes(b)));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn setup() -> T {
    let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base = tmp();
    // SAFETY: tests hold LOCK; no other thread reads the environment meanwhile.
    unsafe {
        std::env::set_var("APPDATA", base.join("config"));
        std::env::set_var("XDG_CONFIG_HOME", base.join("config"));
        for (k, _) in std::env::vars() {
            if k.starts_with("CLASSROOM_SYNC_") {
                std::env::remove_var(k);
            }
        }
    }
    let fake = Fake::start();
    let google = fake.google();
    T { _g: g, fake, g: google, p: P(Prov::new()), root: base.join("Classroom"), logs: Default::default(), switched: Default::default() }
}

fn set_env(k: &str, v: &str) {
    // SAFETY: see setup()
    unsafe { std::env::set_var(k, v) }
}

impl T {
    fn syncer(&self, mode: &str, f: impl FnOnce(&mut Options)) -> Syncer<'_> {
        let mut o = Options { mode: mode.into(), email: EMAIL.into(), ..Options::default() };
        f(&mut o);
        let logs = self.logs.clone();
        let sw = self.switched.clone();
        let log: Log = Arc::new(move |s| logs.lock().unwrap().push(s.to_string()));
        Syncer::new(&self.g, &self.root, o).log(log).browser(&self.p).on_mode_switch(move |m| sw.lock().unwrap().push(m.into()))
    }

    fn run(&self, mode: &str) -> Result<Stats> {
        self.run_with(mode, |_| {})
    }

    /// Like the Python tests: API mode gets a working Drive, the others a blocked one.
    fn run_with(&self, mode: &str, f: impl FnOnce(&mut Options)) -> Result<Stats> {
        self.fake.d().blocked = mode != "api";
        self.syncer(mode, f).run(&[course()])
    }

    fn manifest(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.root.join(".classroom-sync.json")).unwrap()).unwrap()
    }
    fn write_manifest(&self, m: &Value) {
        std::fs::create_dir_all(&self.root).unwrap();
        std::fs::write(self.root.join(".classroom-sync.json"), m.to_string()).unwrap();
    }
    fn tree(&self) -> BTreeSet<String> {
        fn walk(dir: &Path, root: &Path, out: &mut BTreeSet<String>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, root, out);
                } else if !["_info.md", ".classroom-sync.json"].contains(&p.file_name().unwrap().to_str().unwrap()) {
                    out.insert(p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
                }
            }
        }
        let mut out = BTreeSet::new();
        walk(&self.root, &self.root, &mut out);
        out
    }
    fn read(&self, rel: &str) -> Vec<u8> {
        std::fs::read(self.root.join(rel)).unwrap()
    }
    fn text(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root.join(rel)).unwrap().replace("\r\n", "\n")
    }
    fn logged(&self, line: &str) -> bool {
        self.logs.lock().unwrap().iter().any(|l| l == line)
    }
    fn logged_part(&self, part: &str) -> bool {
        self.logs.lock().unwrap().iter().any(|l| l.contains(part))
    }
    /// SubmissionTest's data: two pages of my submissions.
    fn with_submissions(&self) {
        let mut d = self.fake.d();
        d.materials = sub_materials();
        d.work = sub_work();
        let s = subs();
        d.sub_pages = vec![s[..1].to_vec(), s[1..].to_vec()];
    }
    fn sub(&self, i: usize, f: impl FnOnce(&mut Value)) {
        let mut d = self.fake.d();
        let (page, idx) = if i == 0 { (0, 0) } else { (1, i - 1) };
        f(&mut d.sub_pages[page][idx]);
    }
}

fn mtime(p: &Path) -> i64 {
    std::fs::metadata(p).unwrap().modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}
fn stats(new: u32, updated: u32, unchanged: u32, failed: u32, submitted: u32) -> Stats {
    Stats { new, updated, unchanged, failed, submitted }
}

// ── API mode ─────────────────────────────────────────────────────────────

#[test]
fn api_layout_dates_names_and_second_run() {
    let t = setup();
    assert_eq!(t.run("api").unwrap(), stats(3, 0, 0, 1, 0));
    assert_eq!(t.tree(), expected());
    let lab = format!("{}/Assignments/2026-09-05 Lab 1", c());
    assert_eq!(t.read(&format!("{lab}/Lab sheet.docx")), b"exported f3");
    assert_eq!(mtime(&t.root.join(format!("{lab}/Lab sheet.docx"))), parse_time(Some("2026-09-05T07:00:00Z")).timestamp());
    let info = t.text(&format!("{lab}/_info.md"));
    assert!(info.contains("- Points: 10") && info.contains("- Due: 2026-09-1"), "{info}");
    // byte-identical to the Python app's: CRLF on Windows (write_text), so nothing is rewritten after switching
    let raw = t.read(&format!("{lab}/_info.md"));
    let crlf = raw.windows(2).filter(|w| w == b"\r\n").count();
    assert_eq!(crlf, if cfg!(windows) { info.matches('\n').count() } else { 0 });
    let lec1 = t.text(&format!("{}/Materials/2026-09-01 Lecture 1/_info.md", c()));
    for s in ["Exam key.pdf (open online)", "Form: Quiz", "YouTube: Intro"] {
        assert!(lec1.contains(s), "{lec1}");
    }
    let mut dirs: Vec<_> = std::fs::read_dir(t.root.join(c()).join("Materials")).unwrap().map(|e| e.unwrap().file_name()).collect();
    dirs.sort();
    assert_eq!(dirs[0], "2026-09-01 Lecture 1");
    // fix check: folder mtimes are the posting dates too
    assert_eq!(mtime(&t.root.join(format!("{}/Materials/2026-09-01 Lecture 1", c()))), parse_time(Some("2026-09-01T08:00:00Z")).timestamp());
    assert_eq!(t.run("api").unwrap().unchanged, 3);
    assert_eq!(t.p.0.n(), 0);
}

// ── chromium mode ────────────────────────────────────────────────────────

#[test]
fn chromium_first_sync_then_resync_starts_no_browser() {
    let t = setup();
    assert_eq!(t.run("chromium").unwrap(), stats(3, 0, 0, 1, 0));
    assert_eq!(t.tree(), expected());
    let edge = t.p.0.last();
    assert!(edge.closed.load(Ordering::SeqCst));
    // the Form is never fetched; "locked" gets no answer in pieces, then as a browser download
    let urls = edge.urls.lock().unwrap().clone();
    assert_eq!(urls.len(), 5, "{urls:?}");
    assert!(urls.contains(&"https://drive.usercontent.google.com/download?id=f1&export=download&confirm=t&authuser=student%40ewu.edu.bd".into()));
    assert!(urls.iter().all(|u| u.contains("authuser=student%40ewu.edu.bd")));
    let m = t.manifest();
    assert_eq!(m["files"]["w1:f3"], json!({"path": format!("{}/Assignments/2026-09-05 Lab 1/Lab sheet.docx", c()),
                                           "itemUpdateTime": "2026-09-05T09:00:00Z"}));
    assert_eq!(m["failed"], json!({"m1:locked": "2026-09-01T08:00:00Z"}));
    let notes = t.root.join(format!("{}/Materials/2026-09-01 Lecture 1/notes.pdf", c()));
    assert_eq!(std::fs::read(&notes).unwrap(), b"edge f1");
    assert_eq!(mtime(&notes), parse_time(Some("2026-09-01T08:00:00Z")).timestamp());

    assert_eq!(t.run("chromium").unwrap(), stats(0, 0, 3, 1, 0));
    assert_eq!(t.p.0.n(), 1); // re-sync opened nothing
}

#[test]
fn chromium_changed_post_is_downloaded_again_in_place() {
    let t = setup();
    t.run("chromium").unwrap();
    t.fake.d().work[0]["updateTime"] = json!("2026-09-06T10:00:00Z");
    let s = t.run("chromium").unwrap();
    assert_eq!((s.updated, s.new), (1, 0));
    assert_eq!(t.tree(), expected());
}

#[test]
fn chromium_parallel_downloads() {
    let t = setup();
    set_env("CLASSROOM_SYNC_BROWSER_PARALLEL", "3");
    assert_eq!(t.syncer("chromium", |_| {}).parallel, 3);
    assert_eq!(t.run("chromium").unwrap(), stats(3, 0, 0, 1, 0));
    assert_eq!(t.tree(), expected());
    let edge = t.p.0.last();
    assert_eq!((edge.urls.lock().unwrap().len(), edge.closed.load(Ordering::SeqCst)), (5, true));
    for (v, want) in [("99", 4), ("zero", 1), ("0", 1)] {
        set_env("CLASSROOM_SYNC_BROWSER_PARALLEL", v);
        assert_eq!(t.syncer("chromium", |_| {}).parallel, want, "{v}");
    }
    let s = t.syncer("chromium", |o| {
        o.connections = 8.0;
        o.speed_limit = 500.0
    }); // the GUI settings
    assert_eq!((s.connections, s.speed_limit), (8, 500.0 * 1024.0));
    set_env("CLASSROOM_SYNC_CONNECTIONS", "99"); // env wins, clamped
    assert_eq!(t.syncer("chromium", |o| o.connections = 8.0).connections, 16);
}

#[test]
fn chromium_browser_path_setting_and_snap_warning() {
    let t = setup();
    *t.p.0.found.lock().unwrap() = Ok(("chromium".into(), "/snap/bin/chromium".into()));
    t.run_with("chromium", |o| o.browser_path = "/snap/bin/chromium".into()).unwrap();
    assert_eq!(*t.p.0.asked.lock().unwrap(), vec!["/snap/bin/chromium".to_string()]);
    assert_eq!(t.p.0.last().exe, "/snap/bin/chromium");
    assert!(t.logged_part("snap/flatpak"));
    assert!(t.logged_part("Starting Chromium (hidden): /snap/bin/chromium"));
}

#[test]
fn chromium_failed_files_are_retried_a_day_later_with_googles_reason() {
    let t = setup();
    t.p.0.refused.lock().unwrap().insert("locked".into(), "Too many users have viewed or downloaded this file recently.".into());
    t.write_manifest(&json!({"failed": {"locked": "2026-09-01T08:00:00Z"}})); // an older build's failure: no failed_at
    assert_eq!(t.run("chromium").unwrap().failed, 1);
    assert!(t.p.0.last().urls.lock().unwrap().iter().any(|u| u.contains("id=locked"))); // tried again
    assert!(t.logged("    ! Exam key.pdf: Google refused: Too many users have viewed or downloaded this file recently."));
    assert_eq!(t.run("chromium").unwrap(), stats(0, 0, 3, 1, 0));
    assert_eq!(t.p.0.n(), 1); // skipped today: no browser started
    let mut m = t.manifest();
    let at = m["failed_at"]["m1:locked"].as_i64().unwrap();
    m["failed_at"]["m1:locked"] = json!(at - 2 * 86400);
    t.write_manifest(&m);
    t.run("chromium").unwrap();
    assert!(t.p.0.last().urls.lock().unwrap().iter().any(|u| u.contains("id=locked"))); // a day later
    assert_eq!(t.p.0.n(), 2);
}

#[test]
fn chromium_not_signed_in_stops_without_marking_files_failed() {
    let t = setup();
    t.p.0.signed_in.store(false, Ordering::SeqCst);
    assert!(matches!(t.run("chromium"), Err(Error::NotSignedIn(_))));
    let edge = t.p.0.last();
    assert!(edge.urls.lock().unwrap().is_empty() && edge.closed.load(Ordering::SeqCst));
    assert_eq!(t.manifest().get("failed").cloned().unwrap_or(json!({})), json!({}));
}

#[test]
fn chromium_three_failures_at_start_abort() {
    let t = setup();
    t.p.0.filenames.lock().unwrap().clear();
    let e = t.run("chromium").unwrap_err();
    assert!(e.is_setup() && e.to_string().contains("Sign in to Google for downloads"), "{e}");
    assert!(t.p.0.last().closed.load(Ordering::SeqCst));
}

#[test]
fn chromium_stop_closes_browser() {
    let t = setup();
    let stop = Stop::new();
    *t.p.0.stop_on_download.lock().unwrap() = Some(stop.clone());
    t.fake.d().blocked = true;
    let r = t.syncer("chromium", |_| {}).stop(stop).run(&[course()]);
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    assert!(t.p.0.last().closed.load(Ordering::SeqCst));
}

// ── fallback ─────────────────────────────────────────────────────────────

#[test]
fn fallback_blocked_drive_switches_to_chromium() {
    let t = setup();
    t.fake.d().blocked = true;
    let mut s = t.syncer("auto", |_| {});
    assert_eq!(s.run(&[course()]).unwrap().new, 3);
    assert_eq!(s.mode, "chromium");
    assert_eq!(*t.switched.lock().unwrap(), vec!["chromium".to_string()]);
    assert_eq!(t.p.0.n(), 1); // the sign-in check's session is reused
}

#[test]
fn fallback_blocked_drive_and_not_signed_in() {
    let t = setup();
    t.p.0.signed_in.store(false, Ordering::SeqCst);
    assert!(matches!(t.run("auto"), Err(Error::NotSignedIn(_))));
    assert!(t.switched.lock().unwrap().is_empty());
    assert!(t.p.0.last().closed.load(Ordering::SeqCst));
}

#[test]
fn fallback_no_chromium_browser_is_a_setup_error() {
    // D1: the default-browser mode is gone; NoBrowser (with install hints) reaches the user
    let t = setup();
    *t.p.0.found.lock().unwrap() = Err(Error::NoBrowser("No Chromium-based browser".into()));
    t.fake.d().blocked = true;
    let r = t.syncer("auto", |_| {}).run(&[]);
    assert!(matches!(r, Err(Error::NoBrowser(_))), "{r:?}");
    assert!(t.switched.lock().unwrap().is_empty());
    assert_eq!(t.p.0.n(), 0);
}

#[test]
fn fallback_explicit_api_mode_does_not_fall_back() {
    let t = setup();
    t.fake.d().blocked = true;
    assert!(matches!(t.syncer("api", |_| {}).run(&[course()]), Err(Error::DriveBlocked(_))));
}

#[test]
fn fallback_auto_keeps_api_when_drive_works() {
    let t = setup();
    t.fake.d().blocked = false;
    let mut s = t.syncer("auto", |_| {});
    s.run(&[]).unwrap();
    assert_eq!(s.mode, "api");
}

#[test]
fn fallback_env_mode_override() {
    let t = setup();
    assert_eq!(t.syncer("edge", |_| {}).mode, "chromium"); // old name still accepted
    assert_eq!(t.syncer("browser", |_| {}).mode, "chromium"); // D1: old default-browser setting
    set_env("CLASSROOM_SYNC_MODE", "Edge");
    t.fake.d().blocked = true;
    let mut s = t.syncer("api", |_| {});
    s.run(&[]).unwrap();
    assert_eq!((s.mode.as_str(), t.fake.d().about_calls, t.p.0.n()), ("chromium", 0, 0));
    set_env("CLASSROOM_SYNC_MODE", "playwright");
    let e = t.syncer("auto", |_| {}).run(&[]).unwrap_err();
    assert!(e.is_setup() && e.to_string().contains("CLASSROOM_SYNC_MODE"), "{e}");
}

// ── my turned-in work ────────────────────────────────────────────────────

#[test]
fn submissions_turned_in_work_both_modes() {
    for mode in ["api", "chromium"] {
        let mut t = setup();
        t.with_submissions();
        t.root = tmp().join("Classroom");
        let s = t.run(mode).unwrap();
        assert_eq!(t.tree(), sub_expected(), "{mode}"); // CREATED (Lab 2) skipped: no drafts
        // one paged call per course for all assignments
        let calls = t.fake.d().sub_calls.clone();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls.iter().all(|q| q.contains("userId=me") && q.contains("pageSize=100")), "{calls:?}");
        assert_eq!((s.new, s.submitted), (9, 4), "{mode}");
        assert!(t.logged("    ↑ my file: main.cpp"));
        let dp = dp_dir();
        assert_eq!(mtime(&t.root.join(format!("{dp}/Turned in/main.cpp"))), parse_time(Some(TURNED)).timestamp()); // the latest turn-in
        // three separate copies of f1, with their own manifest keys
        let m = t.manifest();
        let f1: BTreeSet<&str> = m["files"].as_object().unwrap().keys().filter(|k| k.ends_with(":f1")).map(String::as_str).collect();
        assert_eq!(f1, ["m1:f1", "m3:f1", "w2:sub:f1"].into());
        assert_eq!(m["files"]["w2:sub:s3"]["path"], json!(format!("{dp}/Turned in/Report draft.docx")));

        let info = t.text(&format!("{dp}/_info.md"));
        let local = classroom_core::naming::local_minutes(parse_time(Some(TURNED)));
        for s in ["## My submission", "- State: Turned in", &format!("- Turned in: {local}"), "- Late",
                  "- Open my submission: https://classroom.google.com/c/x/a/w2/submissions/me",
                  "  - Turned in/main.cpp", "  - Turned in/Report draft.docx", "  - [My repo](https://github.com/me/dp)"] {
            assert!(info.contains(s), "{mode}: {s:?} not in\n{info}");
        }
        let quiz = t.text(&format!("{}/Assignments/2026-03-07 Quiz 1/_info.md", c()));
        for s in ["- State: Returned", "- Grade: 8 / 10", "- My answer: O(n log n)"] {
            assert!(quiz.contains(s), "{quiz}");
        }
        let lab2 = t.text(&format!("{}/Assignments/2026-03-08 Lab 2/_info.md", c()));
        assert!(lab2.contains("- State: Not turned in"));
        assert!(lab2.contains("[draft.py (open online)](https://drive.google.com/file/d/s4/view)"), "{lab2}");

        let s = t.run(mode).unwrap(); // second sync: nothing downloaded
        assert_eq!((s.new, s.updated, s.submitted), (0, 0, 0), "{mode}");
        assert!(t.p.0.n() <= 1); // no browser started again
    }
}

#[test]
fn submissions_drafts_then_turned_in() {
    let t = setup();
    t.with_submissions();
    t.run_with("chromium", |o| o.drafts = true).unwrap();
    let lab2 = format!("{}/Assignments/2026-03-08 Lab 2/Turned in", c());
    assert!(t.tree().contains(&format!("{lab2}/_not turned in yet/draft.py")));
    t.sub(2, |s| {
        s["state"] = json!("TURNED_IN");
        s["updateTime"] = json!("2026-03-11T08:00:00Z");
        s["submissionHistory"] = json!([turned_in_at("2026-03-11T08:00:00Z")]);
    });
    let s = t.run_with("chromium", |o| o.drafts = true).unwrap();
    assert_eq!((s.new, s.submitted), (1, 1));
    let tree = t.tree();
    assert!(tree.contains(&format!("{lab2}/draft.py")) && tree.contains(&format!("{lab2}/_not turned in yet/draft.py")));
}

#[test]
fn submissions_off_and_env() {
    let t = setup();
    t.with_submissions();
    t.run_with("chromium", |o| o.submissions = false).unwrap();
    assert!(!t.tree().iter().any(|p| p.contains("Turned in")));
    assert!(t.fake.d().sub_calls.is_empty());
    set_env("CLASSROOM_SYNC_SUBMISSIONS", "0");
    set_env("CLASSROOM_SYNC_DRAFTS", "1");
    let s = t.syncer("chromium", |o| {
        o.submissions = true;
        o.drafts = false
    });
    assert_eq!((s.submissions, s.drafts), (false, true));
    set_env("CLASSROOM_SYNC_SUBMISSIONS", "1");
    set_env("CLASSROOM_SYNC_DRAFTS", "junk");
    let s = t.syncer("chromium", |o| {
        o.submissions = false;
        o.drafts = false
    });
    assert_eq!((s.submissions, s.drafts), (true, false));
}

#[test]
fn submissions_resubmitted_with_other_files_keeps_the_old_ones() {
    let t = setup();
    t.with_submissions();
    t.run("chromium").unwrap();
    t.sub(0, |s| {
        s["updateTime"] = json!("2026-03-15T08:00:00Z");
        s["assignmentSubmission"] = json!({"attachments": [sub_file("s5", "main.cpp", None)]});
    });
    t.run("chromium").unwrap();
    let mine = format!("{}/Turned in", dp_dir());
    assert_eq!(t.read(&format!("{mine}/main.cpp")), b"edge s1"); // never overwritten
    assert_eq!(t.read(&format!("{mine}/main (2).cpp")), b"edge s5");
    assert!(t.root.join(format!("{mine}/lab3.zip")).exists());
    let info = t.text(&format!("{}/_info.md", dp_dir()));
    assert!(info.contains("  - Turned in/main (2).cpp") && !info.contains("  - Turned in/lab3.zip"), "{info}");
}

#[test]
fn submissions_missing_own_file_is_remembered_until_the_submission_changes() {
    let t = setup();
    t.with_submissions();
    t.p.0.refused.lock().unwrap().insert("gone".into(), "Sorry, the file you have requested does not exist.".into());
    t.sub(0, |s| s["assignmentSubmission"]["attachments"].as_array_mut().unwrap().push(sub_file("gone", "old.c", None)));
    t.run("chromium").unwrap();
    assert!(t.logged("    ! old.c: Google refused: Sorry, the file you have requested does not exist."));
    let mut m = t.manifest();
    assert_eq!(m["failed"]["w2:sub:gone"], json!("2026-03-10T10:00:05Z"));
    let at = m["failed_at"]["w2:sub:gone"].as_i64().unwrap();
    m["failed_at"]["w2:sub:gone"] = json!(at - 2 * 86400); // a day later: still not retried
    t.write_manifest(&m);
    let s = t.run("chromium").unwrap();
    assert_eq!((s.failed, t.p.0.n()), (2, 1)); // + "locked"; no browser
    t.sub(0, |s| s["updateTime"] = json!("2026-03-16T08:00:00Z"));
    t.run("chromium").unwrap();
    assert!(t.p.0.last().urls.lock().unwrap().iter().any(|u| u.contains("id=gone")));
}

#[test]
fn submissions_old_manifest_keys_are_migrated_without_downloads() {
    for mode in ["api", "chromium"] {
        let mut t = setup();
        t.root = tmp().join("Classroom");
        t.run(mode).unwrap();
        let mut m = t.manifest();
        for table in ["files", "failed", "failed_at"] {
            // how an older build wrote them
            let old: serde_json::Map<String, Value> = m.get(table).and_then(Value::as_object).cloned().unwrap_or_default()
                .into_iter().map(|(k, v)| (k.rsplit(':').next().unwrap().to_string(), v)).collect();
            m[table] = Value::Object(old);
        }
        t.write_manifest(&m);
        let n = t.p.0.n();
        assert_eq!(t.run(mode).unwrap(), stats(0, 0, 3, 1, 0), "{mode}");
        assert_eq!(t.p.0.n(), n, "{mode}: no browser for the re-sync");
        let m = t.manifest();
        let keys: BTreeSet<&str> = m["files"].as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["m1:f1", "m2:f2", "w1:f3"].into());
        if mode == "chromium" {
            let failed: BTreeSet<&str> = m["failed"].as_object().unwrap().keys().map(String::as_str).collect();
            assert_eq!(failed, ["m1:locked"].into());
        }
    }
}

#[test]
fn submissions_old_duplicate_entry_goes_to_its_own_post() {
    // The bug: f1 in two posts had one entry. After migration the post holding the file keeps it.
    let t = setup();
    t.with_submissions();
    let lec1 = format!("{}/Materials/2026-09-01 Lecture 1", c());
    std::fs::create_dir_all(t.root.join(&lec1)).unwrap();
    std::fs::write(t.root.join(format!("{lec1}/notes.pdf")), b"old").unwrap();
    t.write_manifest(&json!({
        "items": {"m1": lec1, "m3": format!("{}/Materials/2026-09-15 Lecture 1 again", c())},
        "files": {"f1": {"path": format!("{lec1}/notes.pdf"), "itemUpdateTime": "2026-09-15T08:00:00Z"}}}));
    t.run_with("chromium", |o| o.submissions = false).unwrap();
    assert_eq!(t.read(&format!("{lec1}/notes.pdf")), b"old"); // not fetched again
    assert_eq!(t.manifest()["files"]["m1:f1"]["path"], json!(format!("{lec1}/notes.pdf")));
    assert!(t.tree().contains(&format!("{}/Materials/2026-09-15 Lecture 1 again/notes.pdf", c())));
}

// ── fixes in the Rust port (PARITY.md §3) ────────────────────────────────

#[test]
fn fix_b_html_page_is_not_saved_as_the_file() {
    let t = setup();
    t.p.0.contents.lock().unwrap().insert("f1".into(), b"\n<!DOCTYPE html><html><title>Sign in</title></html>".to_vec());
    let s = t.run("chromium").unwrap();
    assert_eq!(s.failed, 2);
    assert!(!t.tree().iter().any(|p| p.ends_with("notes.pdf")));
    assert!(t.logged("    ! notes.pdf: Google sent a web page instead of the file (sign-in or error page)"));
    assert_eq!(t.manifest()["failed"]["m1:f1"], json!("2026-09-01T08:00:00Z"));
    assert!(std::fs::read_dir(classroom_core::paths::config_dir().join("partial")).unwrap().next().is_none());
}

#[test]
fn fix_c_a_file_without_any_extension_gets_one_from_its_content() {
    let t = setup();
    t.fake.d().materials = vec![json!({"id": "m9", "title": "Lab material on Isometric Projection",
        "creationTime": "2025-05-12T07:30:33Z", "updateTime": "2025-05-12T07:30:33Z",
        "materials": [drive_file("x1", "Isometric Projection", "https://drive.google.com/file/d/x1/view")]})];
    t.p.0.filenames.lock().unwrap().insert("x1".into(), "Isometric Projection".into());
    t.p.0.contents.lock().unwrap().insert("x1".into(), b"%PDF-1.7 drawing".to_vec());
    t.run("chromium").unwrap();
    let want = format!("{}/Materials/2025-05-12 Lab material on Isometric Projection/Isometric Projection.pdf", c());
    assert!(t.tree().contains(&want), "{:?}", t.tree());
    assert!(t.logged("    ↓ Isometric Projection.pdf  (chromium)")); // the log names the saved file
}

#[test]
fn fix_d1_whitespace_only_announcement_does_not_crash() {
    let t = setup();
    t.fake.d().announcements = vec![json!({"id": "a1", "text": " \n \t", "creationTime": "2026-09-02T08:00:00Z"}),
                                   json!({"id": "a2", "text": "Quiz moved\nto Monday", "creationTime": "2026-09-03T08:00:00Z"})];
    t.run_with("chromium", |o| o.announcements = true).unwrap();
    let ann = t.root.join(c()).join("Announcements");
    assert!(ann.join("2026-09-02 Announcement").is_dir());
    assert!(ann.join("2026-09-03 Quiz moved").is_dir());
    let info = std::fs::read_to_string(ann.join("2026-09-03 Quiz moved/_info.md")).unwrap().replace("\r\n", "\n");
    assert!(info.contains("## Description\n\nQuiz moved\nto Monday"), "{info}");
}

#[test]
fn fix_d2_an_untracked_file_is_never_overwritten() {
    for mode in ["api", "chromium"] {
        let mut t = setup();
        t.root = tmp().join("Classroom");
        let lec1 = format!("{}/Materials/2026-09-01 Lecture 1", c());
        std::fs::create_dir_all(t.root.join(&lec1)).unwrap();
        std::fs::write(t.root.join(format!("{lec1}/notes.pdf")), b"my own notes").unwrap(); // no manifest
        t.run(mode).unwrap();
        assert_eq!(t.read(&format!("{lec1}/notes.pdf")), b"my own notes", "{mode}");
        assert!(t.root.join(format!("{lec1}/notes (2).pdf")).exists(), "{mode}");
        assert_eq!(t.run(mode).unwrap().new, 0, "{mode}: and it stays one copy");
    }
}

#[test]
fn dry_run_writes_nothing() {
    let t = setup();
    t.run("chromium").unwrap();
    let before = std::fs::read(t.root.join(".classroom-sync.json")).unwrap();
    let tree = t.tree();
    t.fake.d().work[0]["updateTime"] = json!("2026-09-06T10:00:00Z"); // would be re-downloaded
    t.run_with("chromium", |o| o.dry_run = true).unwrap();
    assert!(t.logged("    ↓ Lab sheet  (chromium)"));
    assert_eq!(std::fs::read(t.root.join(".classroom-sync.json")).unwrap(), before);
    assert_eq!(t.tree(), tree);
    assert_eq!(t.p.0.n(), 1); // no browser for a dry run

    let fresh = tmp().join("Classroom");
    t.fake.d().blocked = true;
    Syncer::new(&t.g, &fresh, Options { mode: "chromium".into(), dry_run: true, ..Default::default() })
        .log(Arc::new(|_| {})).browser(&t.p).run(&[course()]).unwrap();
    assert!(!fresh.exists());
}
