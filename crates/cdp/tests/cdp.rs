//! Session against a fake CDP websocket server, and browser discovery on a fake OS (no real
//! browser needed). Port of legacy-python/tests/test_cdp_browser.py.
//!
//! CLASSROOM_SYNC_TEST_REAL_BROWSER=1 also runs `real_browser`, which starts the installed
//! Chromium-based browser headless on a throwaway profile (never the app's or yours).

use base64::Engine;
use cdp::{Config, Os, Process, Session};
use classroom_core::engine::{self, Download, Limiter};
use classroom_core::{Error, Log, Stop};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tungstenite::Message;
use tungstenite::handshake::server::{Request, Response};

static LOCK: Mutex<()> = Mutex::new(()); // env vars and %APPDATA% are process-wide

fn file_bytes() -> Vec<u8> {
    (0..4).flat_map(|_| 0..=255u8).collect() // what fetch() ranges are cut from
}

fn tmp() -> PathBuf {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).unwrap();
    let d = std::env::temp_dir().join(format!("cs-cdp-test-{}", u64::from_le_bytes(b)));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn set_env(k: &str, v: &str) {
    // SAFETY: tests hold LOCK
    unsafe { std::env::set_var(k, v) }
}

// ── fake browser ─────────────────────────────────────────────────────

#[derive(Default)]
struct Fake {
    args: Vec<String>,
    calls: Vec<(String, Value, Option<String>)>,
    origin: Option<String>,
    staging: Option<PathBuf>,
    urls: HashMap<String, String>,
    fetches: Vec<(String, String, u64, u64)>, // (sessionId, url, start, end)
    signed_in: bool,
    n: u32,
    exited: bool,
    killed: bool,
}

type F = Arc<Mutex<Fake>>;

fn methods(f: &F) -> Vec<String> {
    f.lock().unwrap().calls.iter().map(|c| c.0.clone()).collect()
}
fn params(f: &F, method: &str) -> Value {
    f.lock().unwrap().calls.iter().find(|c| c.0 == method).map(|c| c.1.clone()).expect(method)
}

/// What PAGE_STATE reads on a page, by the URL's last part.
fn page(url: &str) -> Value {
    match url.rsplit('/').next().unwrap() {
        "quota" => json!({"status": 200, "error": "Too many users have viewed or downloaded this file recently."}),
        "missing" => json!({"status": 404, "title": "Error 404 (Not Found)!!1"}),
        "virus" => json!({"status": 200, "next": "https://drive.usercontent.google.com/file/big.pdf"}),
        _ => json!({"status": 200}),
    }
}

/// Browser-level CDP endpoint, scripted by URL:
/// `.../file/<name>` a download that completes ("slow" in the name: never completes);
/// `needs-login` a page redirected to accounts.google.com; classroom.google.com stays (signed
/// in) or goes to edu.google.com; anything else an HTML page and no download (see `page`).
fn handle(f: &F, msg: &Value) -> (Value, Vec<Value>, bool) {
    let (m, p) = (msg["method"].as_str().unwrap(), msg["params"].clone());
    let sid = msg["sessionId"].as_str().map(String::from);
    let mut d = f.lock().unwrap();
    d.calls.push((m.into(), p.clone(), sid.clone()));
    let tid = sid.as_deref().map(|s| s[1..].to_string()).unwrap_or_default();
    let mut after = vec![];
    let result = match m {
        "Browser.setDownloadBehavior" => {
            d.staging = Some(p["downloadPath"].as_str().unwrap().into());
            json!({})
        }
        "Browser.getVersion" => json!({"userAgent": "Mozilla/5.0 (Windows NT 10.0) HeadlessChrome/140.0 Safari/537.36 Edg/140.0"}),
        "Target.createTarget" => {
            d.n += 1;
            let t = format!("T{}", d.n);
            d.urls.insert(t.clone(), p["url"].as_str().unwrap().into());
            after.push(json!({"method": "Target.targetCreated", "params": {}})); // noise the client must ignore
            json!({"targetId": t})
        }
        "Target.attachToTarget" => json!({"sessionId": format!("S{}", p["targetId"].as_str().unwrap())}),
        "Page.navigate" => {
            let mut url = p["url"].as_str().unwrap().to_string();
            if url.contains("/file/") {
                let (guid, name) = (format!("guid-{tid}"), url.rsplit('/').next().unwrap().to_string());
                after.push(json!({"method": "Browser.downloadWillBegin",
                                  "params": {"frameId": tid, "guid": guid, "url": url, "suggestedFilename": name}}));
                after.push(json!({"method": "Browser.downloadProgress", "params": {"guid": guid, "state": "inProgress"}}));
                if !name.contains("slow") {
                    std::fs::write(d.staging.as_ref().unwrap().join(&guid), name.as_bytes()).unwrap();
                    after.push(json!({"method": "Browser.downloadProgress", "params": {"guid": guid, "state": "completed"}}));
                }
                json!({"frameId": tid, "errorText": "net::ERR_ABORTED"})
            } else {
                if url.contains("classroom.google.com") {
                    url = if d.signed_in { "https://classroom.google.com/h" } else { "https://edu.google.com/workspace-for-education/products/classroom/" }.into();
                } else if url.contains("needs-login") {
                    url = "https://accounts.google.com/ServiceLogin?continue=x".into();
                }
                let loads = !url.contains("never-loads");
                d.urls.insert(tid.clone(), url);
                if !loads {
                    return (json!({"frameId": tid}), after, false);
                }
                after.push(json!({"method": "Page.loadEventFired", "params": {"timestamp": 1}, "sessionId": sid}));
                json!({"frameId": tid})
            }
        }
        "Runtime.evaluate" => {
            let expr = p["expression"].as_str().unwrap();
            let url = d.urls.get(&tid).cloned().unwrap_or_default();
            let value = if expr == "location.origin" {
                let (scheme, rest) = url.split_once("://").unwrap();
                json!(format!("{scheme}://{}", rest.split('/').next().unwrap()))
            } else if expr.starts_with("(async (url") {
                // FETCH_JS(url, start, end, ms)
                let a: Vec<Value> = serde_json::from_str(&format!("[{}]", expr.rsplit_once(")(").unwrap().1.trim_end_matches(')'))).unwrap();
                let (u, a0, b0) = (a[0].as_str().unwrap().to_string(), a[1].as_u64().unwrap(), a[2].as_u64().unwrap());
                d.fetches.push((sid.clone().unwrap(), u.clone(), a0, b0));
                let all = file_bytes();
                let data = &all[a0 as usize..=(b0 as usize).min(all.len() - 1)];
                json!({"status": 206, "url": u, "range": format!("bytes {a0}-{}/{}", a0 + data.len() as u64 - 1, all.len()),
                       "data": base64::engine::general_purpose::STANDARD.encode(data)})
            } else {
                page(&url) // PAGE_STATE
            };
            json!({"result": {"type": "object", "value": value}})
        }
        "Target.getTargetInfo" => {
            let t = p["targetId"].as_str().unwrap();
            json!({"targetInfo": {"targetId": t, "url": d.urls.get(t).cloned().unwrap_or_default()}})
        }
        "Browser.close" => return (json!({}), vec![], true),
        _ => json!({}),
    };
    (result, after, false)
}

fn serve(f: F, listener: TcpListener) {
    let (stream, _) = listener.accept().unwrap();
    let ff = f.clone();
    let mut ws = tungstenite::accept_hdr(stream, move |req: &Request, resp: Response| {
        ff.lock().unwrap().origin = req.headers().get("origin").map(|v| v.to_str().unwrap().to_string());
        Ok(resp)
    })
    .unwrap();
    while let Ok(msg) = ws.read() {
        let Message::Text(t) = msg else { continue };
        let msg: Value = serde_json::from_str(t.as_str()).unwrap();
        let (result, after, close) = handle(&f, &msg);
        let mut answer = json!({"id": msg["id"], "result": result});
        if let Some(s) = msg.get("sessionId") {
            answer["sessionId"] = s.clone();
        }
        let _ = ws.send(Message::text(answer.to_string()));
        for ev in after {
            let _ = ws.send(Message::text(ev.to_string()));
        }
        if close {
            break;
        }
    }
    drop(ws);
    f.lock().unwrap().exited = true; // a clean exit after Browser.close (or the client went away)
}

struct FakeProc(F);

impl Process for FakeProc {
    fn exited(&mut self) -> bool {
        self.0.lock().unwrap().exited
    }
    fn kill(&mut self) {
        let mut d = self.0.lock().unwrap();
        (d.killed, d.exited) = (true, true);
    }
}

struct T {
    _g: MutexGuard<'static, ()>,
    profile: PathBuf,
    last: Arc<Mutex<Option<F>>>,
    signed_in: Arc<Mutex<bool>>,
    launches: Arc<Mutex<u32>>,
}

fn setup() -> T {
    let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base = tmp();
    set_env("APPDATA", base.join("config").to_str().unwrap());
    set_env("XDG_CONFIG_HOME", base.join("config").to_str().unwrap());
    set_env("CLASSROOM_SYNC_BROWSER_TIMEOUT", "1.5");
    T { _g: g, profile: base.join("profile"), last: Default::default(), signed_in: Arc::new(Mutex::new(true)), launches: Default::default() }
}

impl T {
    /// Stands in for spawning the browser: starts a fake CDP endpoint for its --user-data-dir.
    fn spawn(&self) -> impl Fn(&[String]) -> std::io::Result<Box<dyn Process>> + '_ {
        move |args: &[String]| {
            let profile = args.iter().find_map(|a| a.strip_prefix("--user-data-dir=")).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let port = listener.local_addr()?.port();
            let f: F = Arc::new(Mutex::new(Fake { args: args.to_vec(), signed_in: *self.signed_in.lock().unwrap(), ..Default::default() }));
            std::fs::write(Path::new(profile).join("DevToolsActivePort"), format!("{port}\n/devtools/browser/fake\n"))?;
            let ff = f.clone();
            std::thread::spawn(move || serve(ff, listener));
            *self.last.lock().unwrap() = Some(f.clone());
            *self.launches.lock().unwrap() += 1;
            Ok(Box::new(FakeProc(f)) as Box<dyn Process>)
        }
    }
    fn session(&self) -> Result<Session, Error> {
        Session::start(&Config { exe: "fake-edge.exe".into(), profile: self.profile.clone(), headless: true }, &self.spawn(), &Stop::new())
    }
    fn last(&self) -> F {
        self.last.lock().unwrap().clone().unwrap()
    }
}

// ── Session ──────────────────────────────────────────────────────────

#[test]
fn download_completes_and_browser_is_closed() {
    let t = setup();
    let s = t.session().unwrap();
    let (path, name) = s.download("https://docs.google.com/file/Lab sheet.docx", None).unwrap().unwrap();
    assert_eq!(name, "Lab sheet.docx");
    assert_eq!(path, s.staging.join("guid-T1"));
    assert_eq!(std::fs::read(&path).unwrap(), b"Lab sheet.docx");
    let staging = s.staging.clone();
    drop(s);
    let f = t.last();
    let args = f.lock().unwrap().args.clone();
    assert!(args.contains(&format!("--user-data-dir={}", t.profile.display())));
    for a in ["--remote-debugging-port=0", "--headless=new"] {
        assert!(args.contains(&a.to_string()), "{a}");
    }
    assert!(!args.iter().any(|a| a.starts_with("--remote-allow-origins")));
    assert_eq!(f.lock().unwrap().origin, None, "must connect without an Origin header");
    assert_eq!(params(&f, "Browser.setDownloadBehavior"),
               json!({"behavior": "allowAndName", "downloadPath": staging.to_str().unwrap(), "eventsEnabled": true}));
    let ua = params(&f, "Network.setUserAgentOverride")["userAgent"].as_str().unwrap().to_string();
    assert!(!ua.contains("Headless") && ua.contains("Chrome/140.0"), "{ua}");
    let m = methods(&f);
    assert!(m.contains(&"Target.closeTarget".into()));
    assert_eq!(m.last().unwrap(), "Browser.close");
    assert!(!f.lock().unwrap().killed); // exited cleanly
    assert!(!staging.exists());
}

#[test]
fn no_download_returns_none_after_timeout() {
    let t = setup();
    let s = t.session().unwrap();
    let start = Instant::now();
    assert!(s.download("https://docs.google.com/document/d/locked/export?format=docx", None).unwrap().is_none());
    assert!(start.elapsed() < Duration::from_secs(4));
    assert!(!methods(&t.last()).contains(&"Browser.cancelDownload".into()));
}

#[test]
fn redirect_to_sign_in_fails_quickly() {
    let t = setup();
    let s = t.session().unwrap();
    let start = Instant::now();
    let e = s.download("https://docs.google.com/needs-login", None).unwrap_err();
    assert!(matches!(e, Error::NotSignedIn(_)) && e.is_setup());
    assert!(start.elapsed() < Duration::from_secs(1)); // from the load event, not the 1.5 s timeout
}

#[test]
fn error_pages_fail_fast_and_the_virus_warning_is_passed() {
    let t = setup();
    let s = t.session().unwrap();
    let start = Instant::now();
    assert!(matches!(s.download("https://drive.usercontent.google.com/quota", None), Err(Error::Refused(m)) if m.contains("Too many users")));
    assert!(matches!(s.download("https://drive.usercontent.google.com/missing", None), Err(Error::Refused(m)) if m.starts_with("HTTP 404 (Error 404")));
    assert!(start.elapsed() < Duration::from_secs(1)); // from the page, not the 1.5 s timeout
    let (_, name) = s.download("https://drive.usercontent.google.com/virus", None).unwrap().unwrap(); // "Download anyway"
    assert_eq!(name, "big.pdf");
}

#[test]
fn fetch_runs_in_one_tab_on_the_files_site() {
    let t = setup();
    let url = "https://drive.usercontent.google.com/download?id=f1&export=download&confirm=t";
    let s = t.session().unwrap();
    let stop = Stop::new();
    let log: Log = Arc::new(|_| {});
    let fetch = |u: &str, a: u64, b: u64| s.fetch(u, a, b, Some(&stop));
    let o = Download { connections: 4, limiter: &Limiter::new(0.0), stop: &stop, log: &log, piece: 100 };
    let (path, _) = engine::download(&fetch, url, "f1", &tmp(), o).unwrap().unwrap();
    assert_eq!(std::fs::read(path).unwrap(), file_bytes());
    let f = t.last();
    let navs: Vec<Value> = f.lock().unwrap().calls.iter().filter(|c| c.0 == "Page.navigate").map(|c| c.1["url"].clone()).collect();
    assert_eq!(navs, vec![json!("https://drive.usercontent.google.com/robots.txt")]); // same-origin, once
    let d = f.lock().unwrap();
    let who: HashSet<(String, String)> = d.fetches.iter().map(|x| (x.0.clone(), x.1.clone())).collect();
    assert_eq!(who, HashSet::from([("ST1".to_string(), url.to_string())]));
    assert_eq!(d.fetches.len(), 11);
}

#[test]
fn is_signed_in() {
    let t = setup();
    assert!(t.session().unwrap().is_signed_in().unwrap());
    *t.signed_in.lock().unwrap() = false;
    assert!(!t.session().unwrap().is_signed_in().unwrap());
}

#[test]
fn stop_cancels_running_download() {
    let t = setup();
    let stop = Stop::new();
    let s2 = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        s2.set();
    });
    let s = t.session().unwrap();
    assert!(matches!(s.download("https://drive.google.com/file/slow-video.mp4", Some(&stop)), Err(Error::Cancelled)));
    drop(s);
    let f = t.last();
    assert_eq!(params(&f, "Browser.cancelDownload"), json!({"guid": "guid-T1"}));
    assert_eq!(methods(&f).last().unwrap(), "Browser.close");
}

fn set_after(ms: u64) -> Stop {
    let stop = Stop::new();
    let s2 = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(ms));
        s2.set();
    });
    stop
}

#[test]
fn stop_ends_the_waits_of_a_session() {
    let t = setup();
    let cfg = Config { exe: "x".into(), profile: t.profile.clone(), headless: true };
    let s = Session::start(&cfg, &t.spawn(), &set_after(700)).unwrap();
    let start = Instant::now();
    assert!(matches!(s.resolve("https://never-loads/"), Err(Error::Cancelled)));
    drop(s);
    // a browser that never opens its DevTools port
    let f: F = Default::default();
    let spawn = |_: &[String]| Ok(Box::new(FakeProc(f.clone())) as Box<dyn Process>);
    assert!(matches!(Session::start(&cfg, &spawn, &set_after(300)), Err(Error::Cancelled)));
    assert!(f.lock().unwrap().killed);
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
}

#[test]
fn a_stale_lock_file_is_cleared() {
    let t = setup();
    std::fs::create_dir_all(&t.profile).unwrap();
    std::fs::write(t.profile.join("lockfile"), "").unwrap(); // left by a killed browser: nobody holds it
    drop(t.session().unwrap());
    assert!(!t.profile.join("lockfile").exists());
}

/// Stands in for a browser window: a process that holds the profile's lock file.
#[cfg(windows)]
fn holder(profile: &Path) -> std::io::Result<Box<dyn Process>> {
    let lock = profile.join("lockfile");
    let p = cdp::spawn(&[
        POWERSHELL.into(), "-NoProfile".into(), "-Command".into(),
        format!("$f = [IO.File]::Open('{}', 'Create', 'Write', 'Read'); Start-Sleep 60", lock.display()),
    ])?;
    let end = Instant::now() + Duration::from_secs(20);
    while !lock.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(p)
}
#[cfg(windows)]
const POWERSHELL: &str = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";

#[cfg(windows)]
#[test]
fn a_leftover_browser_on_our_profile_is_closed_first() {
    let t = setup();
    std::fs::create_dir_all(&t.profile).unwrap();
    // an orphan, as after a crash: the process that started it is gone
    let lock = t.profile.join("lockfile");
    let hold = format!("$f = [IO.File]::Open('{}', 'Create', 'Write', 'Read'); Start-Sleep 60", lock.display());
    let start = format!("Start-Process {POWERSHELL} -WindowStyle Hidden -ArgumentList '-NoProfile','-Command',\"{hold}\"").replace("$f", "`$f");
    assert!(std::process::Command::new(POWERSHELL).args(["-NoProfile", "-Command", &start]).status().unwrap().success());
    let end = Instant::now() + Duration::from_secs(20);
    while !lock.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(std::fs::remove_file(&lock).is_err(), "nobody holds the lock file");
    let cfg = Config { exe: POWERSHELL.into(), profile: t.profile.clone(), headless: true };
    drop(Session::start(&cfg, &t.spawn(), &Stop::new()).unwrap());
    // one that is ours and running is not a leftover
    let mut mine = holder(&t.profile).unwrap();
    assert!(Session::start(&cfg, &t.spawn(), &Stop::new()).err().unwrap().is_setup());
    assert!(!mine.exited());
    mine.kill();
}

#[cfg(windows)]
#[test]
fn sign_in_window_ends_by_cancel_or_timeout_and_closes_its_browser() {
    let t = setup();
    let cfg = Config { exe: POWERSHELL.into(), profile: t.profile.clone(), headless: true };
    let args = Mutex::new(vec![]);
    let spawn = |a: &[String]| {
        *args.lock().unwrap() = a.to_vec();
        holder(&t.profile)
    };
    let long = Duration::from_secs(180);
    assert!(matches!(cdp::sign_in_window(&cfg, &spawn, &set_after(100), long), Err(Error::Cancelled)));
    assert!(std::fs::remove_file(t.profile.join("lockfile")).is_ok(), "the browser still runs");
    let a = args.lock().unwrap().clone();
    assert!(!a.iter().any(|x| x.contains("remote-debugging") || x.contains("headless")), "{a:?}"); // Google refuses those
    assert!(!cdp::sign_in_window(&cfg, &spawn, &Stop::new(), Duration::from_millis(100)).unwrap());
    assert!(std::fs::remove_file(t.profile.join("lockfile")).is_ok(), "the browser still runs");
    // the user closes it
    let gone = |_: &[String]| Ok(Box::new(FakeProc(Arc::new(Mutex::new(Fake { exited: true, ..Default::default() })))) as Box<dyn Process>);
    assert!(cdp::sign_in_window(&cfg, &gone, &Stop::new(), long).unwrap());
}

#[test]
fn parallel_downloads_are_matched_to_their_tab() {
    let t = setup();
    let s = t.session().unwrap();
    let names: Vec<String> = (0..8).map(|i| format!("file {i}.pdf")).collect();
    std::thread::scope(|sc| {
        let hs: Vec<_> = names.chunks(2).map(|c| sc.spawn(|| c.iter().map(|n| (n, s.download(&format!("https://x/file/{n}"), None))).collect::<Vec<_>>())).collect();
        for h in hs {
            for (want, got) in h.join().unwrap() {
                let (path, name) = got.unwrap().unwrap();
                assert_eq!(&name, want);
                assert_eq!(std::fs::read(path).unwrap(), want.as_bytes());
            }
        }
    });
    assert_eq!(s.pending_events(), 0);
}

#[test]
fn a_failed_start_still_closes_the_browser() {
    let t = setup();
    // the browser exits before writing DevToolsActivePort
    let spawn = |_: &[String]| Ok(Box::new(FakeProc(Arc::new(Mutex::new(Fake { exited: true, ..Default::default() })))) as Box<dyn Process>);
    let e = Session::start(&Config { exe: "x".into(), profile: t.profile.clone(), headless: true }, &spawn, &Stop::new()).err().unwrap();
    assert!(e.is_setup() && e.to_string().contains("closed right after starting"), "{e}");
}

#[test]
fn default_profile_is_per_browser() {
    let t = setup();
    set_env("CLASSROOM_SYNC_HEADLESS", "0");
    let cfg = Config::new(r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe");
    set_env("CLASSROOM_SYNC_HEADLESS", "1");
    assert_eq!(cfg.profile, cdp::profile_dir("brave"));
    drop(Session::start(&cfg, &t.spawn(), &Stop::new()).unwrap());
    let args = t.last().lock().unwrap().args.clone();
    assert!(args.contains(&format!("--user-data-dir={}", cdp::profile_dir("brave").display())));
    assert!(!args.contains(&"--headless=new".to_string()));
}

#[cfg(windows)]
#[test]
fn profile_in_use_is_refused() {
    let t = setup();
    std::fs::create_dir_all(&t.profile).unwrap();
    use std::os::windows::fs::OpenOptionsExt;
    // like Chromium: open without FILE_SHARE_DELETE, so nobody can delete it meanwhile
    let _held = std::fs::OpenOptions::new().write(true).create(true).share_mode(0x1 | 0x2).open(t.profile.join("lockfile")).unwrap();
    let e = t.session().err().unwrap();
    assert!(e.is_setup() && e.to_string().contains("Browser profile in use"), "{e}");
    assert_eq!(*t.launches.lock().unwrap(), 0);
}

#[test]
fn only_generic_chromium_flags() {
    let t = setup();
    drop(t.session().unwrap());
    let args = t.last().lock().unwrap().args.clone();
    let flags: HashSet<&str> = args[1..args.len() - 1].iter().map(|a| a.split('=').next().unwrap()).collect();
    let want: HashSet<&str> = [
        "--user-data-dir", "--remote-debugging-port", "--no-first-run", "--no-default-browser-check", "--headless",
        "--disable-extensions", "--disable-gpu", "--disable-background-networking", "--disable-component-update",
        "--disable-default-apps", "--disable-sync", "--renderer-process-limit", "--blink-settings", "--disable-features",
    ]
    .into();
    assert_eq!(flags, want);
    assert_eq!(args.last().unwrap(), "about:blank");
}

// ── discovery ────────────────────────────────────────────────────────

const EDGE: &str = r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe";
const BRAVE: &str = r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe";
const CHROME: &str = r"C:\Program Files\Google\Chrome\Application\chrome.exe";
const CHROMIUM: &str = r"C:\Users\s\AppData\Local\Chromium\Application\chrome.exe";
const VIVALDI: &str = r"C:\Users\s\AppData\Local\Vivaldi\Application\vivaldi.exe";

fn win_env(k: &str) -> Option<String> {
    match k {
        "ProgramFiles" => Some(r"C:\Program Files".into()),
        "ProgramFiles(x86)" => Some(r"C:\Program Files (x86)".into()),
        "LOCALAPPDATA" => Some(r"C:\Users\s\AppData\Local".into()),
        _ => None,
    }
}

/// find_browser on a fake OS: which files exist, registry App Paths, PATH, env.
fn find(platform: &str, files: &[&str], reg: &[(&str, &str)], which: &[(&str, &str)], browser_path: &str, preferred: &str)
        -> classroom_core::Result<(String, String)> {
    let files: HashSet<String> = files.iter().chain(which.iter().map(|w| &w.1)).map(|s| s.to_string()).collect();
    let exists = |p: &str| files.contains(p);
    let app_paths = |exe: &str| reg.iter().filter(|r| r.0 == exe).map(|r| r.1.to_string()).collect();
    let which_f = |n: &str| which.iter().find(|w| w.0 == n).map(|w| w.1.to_string());
    let var = |k: &str| if k == "CLASSROOM_SYNC_BROWSER_PATH" { Some(browser_path.to_string()) } else { win_env(k) };
    cdp::find_browser_in(&Os { platform, exists: &exists, app_paths: &app_paths, which: &which_f, var: &var }, preferred)
}

fn ok(name: &str, exe: &str) -> (String, String) {
    (name.into(), exe.into())
}

#[test]
fn discovery_windows() {
    // Edge missing (stale registry entry) but Brave present → Brave
    assert_eq!(find("win32", &[BRAVE], &[("msedge.exe", EDGE)], &[], "", "").unwrap(), ok("brave", BRAVE));
    // a registry entry wins over install dirs
    assert_eq!(find("win32", &[BRAVE, CHROME], &[("chrome.exe", CHROME)], &[], "", "").unwrap(), ok("chrome", CHROME));
    // Edge before Chrome before Brave
    assert_eq!(find("win32", &[BRAVE, CHROME, EDGE], &[], &[], "", "").unwrap(), ok("edge", EDGE));
    // per-user Chromium ships chrome.exe; per-user Vivaldi
    assert_eq!(find("win32", &[CHROMIUM], &[], &[], "", "").unwrap(), ok("chromium", CHROMIUM));
    assert_eq!(find("win32", &[VIVALDI], &[], &[], "", "").unwrap(), ok("vivaldi", VIVALDI));
}

#[test]
fn discovery_windows_nothing_found() {
    let e = find("win32", &[], &[("msedge.exe", EDGE)], &[], "", "").unwrap_err();
    assert!(matches!(e, Error::NoBrowser(_)));
    for hint in ["winget install Google.Chrome", "winget install Hibbiki.Chromium", "Choose browser"] {
        assert!(e.to_string().contains(hint), "{hint}");
    }
}

#[test]
fn discovery_explicit_paths() {
    let mine = r"D:\Apps\Brave\brave.exe";
    assert_eq!(find("win32", &[mine, CHROME], &[], &[], "", mine).unwrap(), ok("brave", mine));
    assert_eq!(find("win32", &[mine, CHROME], &[], &[], CHROME, mine).unwrap(), ok("chrome", CHROME)); // env beats the setting
    assert_eq!(find("win32", &[CHROME], &[], &[], "", mine).unwrap(), ok("chrome", CHROME)); // gone
    assert_eq!(find("win32", &[mine], &[], &[], "", &format!(" \"{mine}\" ")).unwrap(), ok("brave", mine)); // pasted with quotes
    let fox = r"C:\Program Files\Mozilla Firefox\firefox.exe";
    let e = find("win32", &[fox, CHROME], &[], &[], "", fox).unwrap_err();
    assert!(matches!(&e, Error::Setup(m) if m.contains("Firefox")), "{e}");
}

#[test]
fn discovery_linux() {
    assert_eq!(find("linux", &[], &[], &[("chromium", "/usr/bin/chromium")], "", "").unwrap(), ok("chromium", "/usr/bin/chromium"));
    assert_eq!(find("linux", &[], &[], &[("google-chrome-stable", "/usr/bin/google-chrome-stable")], "", "").unwrap(),
               ok("chrome", "/usr/bin/google-chrome-stable"));
    // a snap build is used only when nothing else is installed
    let snap = [("chromium-browser", "/snap/bin/chromium"), ("brave-browser", "/usr/bin/brave-browser")];
    assert_eq!(find("linux", &[], &[], &snap, "", "").unwrap(), ok("brave", "/usr/bin/brave-browser"));
    let (name, exe) = find("linux", &[], &[], &[("chromium", "/snap/bin/chromium")], "", "").unwrap();
    assert_eq!((name.as_str(), cdp::sandboxed(&exe)), ("chromium", true));
    assert!(matches!(find("linux", &[], &[], &[], "", ""), Err(Error::NoBrowser(m)) if m.contains("apt install chromium")));
}

#[test]
fn discovery_macos() {
    let brave = "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser";
    assert_eq!(find("darwin", &[brave], &[], &[], "", "").unwrap(), ok("brave", brave));
}

#[test]
fn sandboxed_wrappers() {
    let d = tmp();
    for (name, content, want) in [
        ("flatpak-wrapper", &b"#!/bin/sh\nexec flatpak run org.chromium.Chromium \"$@\"\n"[..], true),
        ("snap-wrapper", b"#!/bin/sh\nexec /snap/bin/chromium \"$@\"\n", true),
        ("chrome-wrapper", b"#!/bin/bash\n# no snapshots here\nexec /opt/google/chrome/chrome\n", false),
        ("chrome-binary", b"\x7fELF\x02\x01 /snap/ inside a binary", false),
    ] {
        std::fs::write(d.join(name), content).unwrap();
        assert_eq!(cdp::sandboxed(d.join(name).to_str().unwrap()), want, "{name}");
    }
    assert!(cdp::sandboxed("/var/lib/flatpak/exports/bin/org.chromium.Chromium"));
}

#[test]
fn browser_names() {
    for (exe, want) in [
        (EDGE, "edge"), (CHROME, "chrome"), (CHROMIUM, "chromium"), (BRAVE, "brave"),
        ("/usr/bin/google-chrome-stable", "chrome"), ("/usr/bin/chromium-browser", "chromium"),
        ("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge", "edge"), (r"C:\Opera GX\opera.exe", "opera"),
        (r"C:\Apps\Some Thing 2.exe", "some-thing-2"),
    ] {
        assert_eq!(cdp::browser_name(exe), want, "{exe}");
    }
}

// ── a real browser (opt-in) ──────────────────────────────────────────

#[test]
fn real_browser() {
    if std::env::var("CLASSROOM_SYNC_TEST_REAL_BROWSER").as_deref() != Ok("1") {
        eprintln!("skipped: set CLASSROOM_SYNC_TEST_REAL_BROWSER=1 (needs an installed Chromium-based browser)");
        return;
    }
    let _t = setup();
    set_env("CLASSROOM_SYNC_BROWSER_TIMEOUT", "5");
    let big: Vec<u8> = (0..5u32 << 20).map(|i| (i * 7 % 251) as u8).collect();
    let big2 = big.clone();
    let srv = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", srv.server_addr().to_ip().unwrap().port());
    std::thread::spawn(move || {
        for req in srv.incoming_requests() {
            let path = req.url().split('?').next().unwrap().to_string();
            let range = req.headers().iter().find(|h| h.field.equiv("Range")).map(|h| h.value.to_string());
            let hdr = |k: &str, v: &str| tiny_http::Header::from_bytes(k, v).unwrap();
            let html = |body: String, status: u16| {
                tiny_http::Response::from_data(format!("<html><title>t</title>{body}</html>").into_bytes())
                    .with_status_code(status).with_header(hdr("Content-Type", "text/html"))
            };
            let r = match path.as_str() {
                "/big" => {
                    let (a, b) = range.as_deref().and_then(|r| r.strip_prefix("bytes="))
                        .and_then(|r| r.split_once('-')).map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap().min(big2.len() - 1)))
                        .unwrap_or((0, big2.len() - 1));
                    let mut resp = tiny_http::Response::from_data(big2[a..=b].to_vec())
                        .with_header(hdr("Content-Type", "application/pdf")).with_header(hdr("ETag", "\"v1\""))
                        .with_header(hdr("Content-Disposition", "attachment; filename=\"Book.pdf\""));
                    if range.is_some() {
                        resp = resp.with_status_code(206).with_header(hdr("Content-Range", &format!("bytes {a}-{b}/{}", big2.len())));
                    }
                    resp
                }
                "/file" => tiny_http::Response::from_data(b"%PDF-1.4 x".repeat(500))
                    .with_header(hdr("Content-Disposition", "attachment; filename=\"Lecture 1.pdf\"")),
                "/gone" => html("<p>Error 404 (Not Found)!!1</p>".into(), 404),
                "/warn" => html("<form id=\"download-form\" action=\"/big\" method=\"get\"><input type=\"submit\" value=\"Download\">\
                                 <input type=\"hidden\" name=\"confirm\" value=\"t\"><input type=\"hidden\" name=\"uuid\" value=\"u1\"></form>".into(), 200),
                "/quota" => html("<p class=\"uc-error-caption\">Sorry</p><p class=\"uc-error-subcaption\">Too many users \
                                  have viewed or downloaded this file recently.</p>".into(), 200),
                _ => html("no access".into(), 200),
            };
            let _ = req.respond(r);
        }
    });
    let profile = tmp().join("real-profile");
    let (_, exe) = cdp::find_browser("").unwrap();
    let cfg = Config { exe: exe.clone(), profile: profile.clone(), headless: true };
    let s = Session::start(&cfg, &cdp::spawn, &Stop::new()).unwrap();
    let (path, name) = s.download(&format!("{base}/file"), None).unwrap().unwrap();
    assert_eq!((name.as_str(), std::fs::metadata(&path).unwrap().len()), ("Lecture 1.pdf", 5000));
    assert!(s.download(&format!("{base}/page"), None).unwrap().is_none());
    assert!(matches!(s.download(&format!("{base}/quota"), None), Err(Error::Refused(m)) if m.contains("Too many users")));
    assert!(matches!(s.download(&format!("{base}/gone"), None), Err(Error::Refused(m)) if m.contains("HTTP 404")));
    let (path, name) = s.download(&format!("{base}/warn"), None).unwrap().unwrap(); // the warning's form, then the file
    assert_eq!(name, "Book.pdf");
    assert!(std::fs::read(path).unwrap() == big);
    // pieces over 4 connections, in the page, after the warning page
    let stop = Stop::new();
    let log: Log = Arc::new(|_| {});
    let lim = Limiter::new(0.0);
    let fetch = |u: &str, a: u64, b: u64| s.fetch(u, a, b, Some(&stop));
    let o = || Download { connections: 4, limiter: &lim, stop: &stop, log: &log, piece: engine::PIECE };
    let (path, name) = engine::download(&fetch, &format!("{base}/warn"), "big", &tmp(), o()).unwrap().unwrap();
    assert_eq!(name, "Book.pdf");
    assert!(std::fs::read(path).unwrap() == big);
    assert!(matches!(engine::download(&fetch, &format!("{base}/quota"), "q", &tmp(), o()), Err(Error::Refused(m)) if m.contains("Too many users")));
    assert!(Session::start(&cfg, &cdp::spawn, &Stop::new()).err().unwrap().is_setup()); // profile busy
    assert!(!s.is_signed_in().unwrap()); // fresh profile (needs internet)
    drop(s);
    assert!(std::fs::remove_file(profile.join("lockfile")).is_ok() || !profile.join("lockfile").exists()); // browser gone
}
