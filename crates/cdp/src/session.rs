//! A hidden browser on our profile, driven over CDP (port of `CDPSession`). Dropping a
//! [`Session`] closes the browser; on Windows a Job Object also kills it if the app dies.

use crate::{COMMON_FLAGS, SIGN_IN_URL, browser_name, leftovers, profile_dir};
use base64::Engine;
use classroom_core::engine::{self, Answer};
use classroom_core::sync::{Browser, Got, NOT_SIGNED_IN};
use classroom_core::naming::py_title;
use classroom_core::{Error, Result, Stop, paths, trace};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tungstenite::protocol::Role;
use tungstenite::{Message, WebSocket};

/// Generic Chromium switches that cut memory for a hidden, download-only browser.
/// None changes the profile: the sign-in window (plain launch) shares it.
pub const LEAN_FLAGS: [&str; 8] = [
    "--disable-gpu",
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-default-apps",
    "--disable-sync",
    "--renderer-process-limit=2",
    "--blink-settings=imagesEnabled=false",
    "--disable-features=Translate,MediaRouter,OptimizationHints",
];
const WANTED_EVENTS: [&str; 3] = ["Browser.downloadWillBegin", "Browser.downloadProgress", "Page.loadEventFired"];

// What a Google page says about the file it stands in for, read by its structure (Google
// translates the words): the virus-scan warning's form and older pages' links lead on to the
// file; uc-error-* is an error page such as "Too many users have viewed or downloaded this file".
const READ_PAGE: &str = r#"(d, base) => {
  const out = {title: d.title};
  const form = d.querySelector('form#download-form');
  const old = d.querySelector('a#uc-download-link[href*="confirm="]');
  const data = (d.documentElement.innerHTML.match(/"downloadUrl":"(https:[^"]+)"/) || [])[1];
  if (form) {
    const u = new URL(form.getAttribute('action') || '', base);
    for (const i of form.querySelectorAll('input[type=hidden][name]')) u.searchParams.set(i.name, i.value);
    out.next = u.href;
  } else if (old) out.next = new URL(old.getAttribute('href'), base).href;
  else if (data) out.next = JSON.parse('"' + data + '"');
  const err = d.querySelector('.uc-error-subcaption') || d.querySelector('.uc-error-caption');
  if (err) out.error = err.textContent.replace(/\s+/g, ' ').trim().slice(0, 300);
  return out;
}"#;

fn page_state() -> String {
    format!(
        "(() => Object.assign(({READ_PAGE})(document, location.href), {{status: \
         (performance.getEntriesByType('navigation')[0] || {{}}).responseStatus || 0}}))()"
    )
}

// The download engine's transport: one range request, run by the page, so the browser adds its
// own cookies (they never leave it). Bytes come back base64-encoded.
fn fetch_js() -> String {
    format!(
        r#"async (url, start, end, ms) => {{
  try {{
    const r = await fetch(url, {{credentials: 'include', cache: 'no-store', signal: AbortSignal.timeout(ms),
                                headers: {{Range: `bytes=${{start}}-${{end}}`}}}});
    const h = k => r.headers.get(k) || '';
    const out = {{status: r.status, url: r.url, range: h('content-range'), etag: h('etag'),
                 modified: h('last-modified'), disposition: h('content-disposition'), type: h('content-type')}};
    if (h('content-type').startsWith('text/html')) {{
      const page = new DOMParser().parseFromString(await r.text(), 'text/html');
      return Object.assign(out, ({READ_PAGE})(page, r.url));
    }}
    if (r.status !== 206) {{ if (r.body) r.body.cancel(); return out; }}
    const blob = await r.blob();
    out.data = await new Promise((ok, ko) => {{ const f = new FileReader();
      f.onload = () => ok(f.result.slice(f.result.indexOf(',') + 1)); f.onerror = () => ko(f.error);
      f.readAsDataURL(blob); }});
    return out;
  }} catch (e) {{ return {{status: 0, message: String(e)}}; }}
}}"#
    )
}

/// The browser process (tests use a fake one).
pub trait Process: Send {
    /// True once it has exited.
    fn exited(&mut self) -> bool;
    fn kill(&mut self);
}

/// Starts the browser with these arguments (args[0] is the exe).
pub type Spawn<'a> = dyn Fn(&[String]) -> std::io::Result<Box<dyn Process>> + 'a;

struct Real {
    child: std::process::Child,
    #[cfg(windows)]
    _job: Option<job::Job>,
}

impl Process for Real {
    fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }
    fn kill(&mut self) {
        let _ = self.child.kill();
    }
}

/// The real launch: no console, no inherited stdio, and (Windows) inside a kill-on-close job.
pub fn spawn(args: &[String]) -> std::io::Result<Box<dyn Process>> {
    let child = std::process::Command::new(&args[0])
        .args(&args[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    trace(&format!("Browser started: {} (pid {})", args[0], child.id()));
    #[cfg(windows)]
    let _job = job::Job::kill_on_close(&child);
    Ok(Box::new(Real {
        child,
        #[cfg(windows)]
        _job,
    }))
}

#[cfg(windows)]
mod job {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };

    /// Closing this handle (normally, or because the app died) kills the browser.
    /// shortcut: the browser is added right after it starts, so a child it spawned in those few
    /// milliseconds is outside the job; Chromium's children exit with their parent anyway.
    pub struct Job(HANDLE);
    // SAFETY: a job handle can be used and closed from any thread.
    unsafe impl Send for Job {}

    impl Job {
        pub fn kill_on_close(child: &std::process::Child) -> Option<Job> {
            // SAFETY: plain Win32 calls on handles we own; info outlives the call.
            unsafe {
                let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if h.is_null() {
                    return None;
                }
                let job = Job(h);
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
                if SetInformationJobObject(h, JobObjectExtendedLimitInformation, (&raw const info).cast(), size) == 0
                    || AssignProcessToJobObject(h, child.as_raw_handle() as HANDLE) == 0
                {
                    return None;
                }
                Some(job)
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: we own the handle.
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Which browser and profile a session uses.
#[derive(Clone, Debug)]
pub struct Config {
    pub exe: String,
    pub profile: PathBuf,
    pub headless: bool,
}

impl Config {
    /// Our profile for this browser; hidden unless CLASSROOM_SYNC_HEADLESS=0.
    pub fn new(exe: &str) -> Config {
        Config {
            exe: exe.into(),
            profile: profile_dir(&browser_name(exe)),
            headless: std::env::var("CLASSROOM_SYNC_HEADLESS").map_or(true, |v| v != "0"),
        }
    }
}

#[derive(Default)]
struct State {
    next_id: u64,
    results: HashMap<u64, Value>,
    events: Vec<Value>,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    cv: Condvar,
}

/// Makes sure no browser runs on our profile: closes one an earlier run left behind and clears
/// its lock file. One in use by this or another Classroom Sync is an error.
fn free_profile(cfg: &Config) -> Result<()> {
    std::fs::create_dir_all(&cfg.profile)?;
    leftovers::close(&cfg.profile, &cfg.exe, false);
    // Windows keeps this file locked while a browser runs on the profile
    match std::fs::remove_file(cfg.profile.join("lockfile")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            let name = py_title(&browser_name(&cfg.exe));
            Err(Error::Setup(format!(
                "Browser profile in use: close {name} and retry.\n\n\
                 A {name} window opened by Classroom Sync (or a sync in another Classroom Sync) is still using it."
            )))
        }
        _ => Ok(()),
    }
}

/// A normal window on our profile for the user to sign in by hand. Returns when they have closed
/// it (true) or `wait` is over (false). In every case, Stop included, the browser is closed.
pub fn sign_in_window(cfg: &Config, spawn: &Spawn, stop: &Stop, wait: Duration) -> Result<bool> {
    free_profile(cfg)?;
    let mut args = vec![cfg.exe.clone(), format!("--user-data-dir={}", cfg.profile.display())];
    args.extend(COMMON_FLAGS.map(String::from));
    args.push(SIGN_IN_URL.into());
    trace("Browser sign-in: opening the window");
    let mut proc = spawn(&args)?;
    let deadline = Instant::now() + wait;
    let (mut seen, mut idle) = (false, None);
    let r = loop {
        // The window counts, not the process: browsers can keep running in the background, and an
        // updated one replaces its own process at the start.
        let pids = leftovers::browsers(&cfg.profile, &cfg.exe, true);
        let open = leftovers::has_window(&pids);
        seen |= open;
        if open || !(seen || (pids.is_empty() && proc.exited())) {
            idle = None;
        } else if idle.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(1500) {
            break Ok(true);
        }
        if stop.is_set() {
            break Err(Error::Cancelled);
        }
        if Instant::now() > deadline {
            break Ok(false);
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    trace(match r {
        Ok(true) => "Browser sign-in: window closed",
        Ok(false) => "Browser sign-in: timed out",
        Err(_) => "Browser sign-in: cancelled",
    });
    leftovers::close(&cfg.profile, &cfg.exe, true);
    proc.kill();
    r
}

/// A running hidden browser. Thread-safe: parallel downloads share one session.
pub struct Session {
    pub staging: PathBuf,
    proc: Mutex<Box<dyn Process>>,
    writer: Mutex<WebSocket<TcpStream>>,
    shared: Arc<Shared>,
    reader: Option<JoinHandle<()>>,
    ua: String,
    fetch_tabs: Mutex<HashMap<String, Option<String>>>, // origin → sessionId of a tab parked there
    stop: Stop,
}

fn loaded(ev: &Value, sid: &str) -> bool {
    ev["method"] == "Page.loadEventFired" && ev["sessionId"] == sid
}

fn text(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or_default().to_string()
}

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s.max(0.0))
}

impl Session {
    /// `stop` ends the start and every wait of the session.
    pub fn start(cfg: &Config, spawn: &Spawn, stop: &Stop) -> Result<Session> {
        stop.check()?;
        free_profile(cfg)?;
        let port_file = cfg.profile.join("DevToolsActivePort");
        let _ = std::fs::remove_file(&port_file);
        let staging = paths::config_dir().join("browser-downloads");
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging)?;
        // Port 0 = a random free port on 127.0.0.1. No --remote-allow-origins: we connect
        // without an Origin header, so web pages can't use the port.
        let mut args = vec![cfg.exe.clone(), format!("--user-data-dir={}", cfg.profile.display())];
        args.extend(COMMON_FLAGS.map(String::from));
        args.extend(["--remote-debugging-port=0".to_string(), "--disable-extensions".to_string()]);
        args.extend(LEAN_FLAGS.map(String::from));
        if cfg.headless {
            args.push("--headless=new".into());
        }
        args.push("about:blank".into());
        let mut proc = spawn(&args)?;
        let (reader, writer) = match connect(&port_file, proc.as_mut(), stop) {
            Ok(c) => c,
            Err(e) => {
                trace(&format!("Browser: {e}"));
                proc.kill();
                return Err(e);
            }
        };
        let shared = Arc::new(Shared::default());
        let reader = std::thread::spawn({
            let shared = shared.clone();
            move || read_loop(reader, &shared)
        });
        // from here on, Drop closes the browser
        let mut s = Session {
            staging,
            proc: Mutex::new(proc),
            writer: Mutex::new(writer),
            shared,
            reader: Some(reader),
            ua: String::new(),
            fetch_tabs: Mutex::new(HashMap::new()),
            stop: stop.clone(),
        };
        let dir = s.staging.to_string_lossy().into_owned();
        s.send("Browser.setDownloadBehavior", json!({"behavior": "allowAndName", "downloadPath": dir, "eventsEnabled": true}), None)?;
        if cfg.headless {
            // "HeadlessChrome" in the UA invites bot checks
            s.ua = text(&s.send("Browser.getVersion", json!({}), None)?, "userAgent").replace("HeadlessChrome", "Chrome");
        }
        Ok(s)
    }

    // ── protocol ───────────────────────────────────────────────────────

    /// One CDP command. Ok(None): no answer in time (or the browser is gone).
    fn call(&self, method: &str, params: Value, session: Option<&str>, timeout: f64, stop: Option<&Stop>) -> Result<Option<Value>> {
        let id = {
            let mut st = self.shared.state.lock().unwrap();
            st.next_id += 1;
            st.next_id
        };
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        if self.writer.lock().unwrap().send(Message::text(msg.to_string())).is_err() {
            return Ok(None);
        }
        let deadline = Instant::now() + secs(timeout);
        let mut st = self.shared.state.lock().unwrap();
        loop {
            if let Some(r) = st.results.remove(&id) {
                if let Some(e) = r.get("error") {
                    return Err(Error::Net(format!("{method}: {}", e["message"].as_str().unwrap_or("error"))));
                }
                return Ok(Some(r.get("result").cloned().unwrap_or_else(|| json!({}))));
            }
            if st.closed {
                return Ok(None);
            }
            if stop.is_some_and(Stop::is_set) {
                return Err(Error::Cancelled);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            st = self.shared.cv.wait_timeout(st, left.min(Duration::from_millis(500))).unwrap().0;
        }
    }

    fn send_t(&self, method: &str, params: Value, session: Option<&str>, timeout: f64, stop: Option<&Stop>) -> Result<Value> {
        self.call(method, params, session, timeout, stop)?.ok_or_else(|| Error::Net(format!("{method}: no answer from the browser")))
    }

    fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value> {
        self.send_t(method, params, session, 30.0, Some(&self.stop))
    }

    fn wait_event(&self, matches: impl Fn(&Value) -> bool, timeout: f64, stop: Option<&Stop>) -> Result<Option<Value>> {
        let deadline = Instant::now() + secs(timeout);
        let mut st = self.shared.state.lock().unwrap();
        loop {
            if let Some(i) = st.events.iter().position(&matches) {
                return Ok(Some(st.events.remove(i)));
            }
            if stop.is_some_and(Stop::is_set) {
                return Err(Error::Cancelled);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || st.closed {
                return Ok(None);
            }
            st = self.shared.cv.wait_timeout(st, left.min(Duration::from_millis(500))).unwrap().0;
        }
    }

    /// A new hidden tab navigated to url → (targetId, sessionId); close it with close_tab.
    fn open(&self, url: &str, timeout: f64) -> Result<(String, String)> {
        let tid = text(&self.send("Target.createTarget", json!({"url": "about:blank"}), None)?, "targetId");
        let sid = (|| {
            let sid = text(&self.send("Target.attachToTarget", json!({"targetId": tid, "flatten": true}), None)?, "sessionId");
            if !self.ua.is_empty() {
                self.send("Network.setUserAgentOverride", json!({"userAgent": self.ua}), Some(&sid))?;
            }
            self.send("Page.enable", json!({}), Some(&sid))?; // for Page.loadEventFired
            self.call("Page.navigate", json!({"url": url}), Some(&sid), timeout, Some(&self.stop))?; // no answer: a download may still begin
            Ok(sid)
        })();
        match sid {
            Ok(sid) => Ok((tid, sid)),
            Err(e) => {
                self.close_tab(&tid, "");
                Err(e)
            }
        }
    }

    fn eval(&self, sid: &str, expression: &str, timeout: f64, stop: Option<&Stop>) -> Result<Value> {
        let r = self.send_t(
            "Runtime.evaluate",
            json!({"expression": expression, "awaitPromise": true, "returnByValue": true}),
            Some(sid),
            timeout,
            stop,
        )?;
        Ok(r["result"]["value"].clone())
    }

    fn url_of(&self, tid: &str) -> Result<String> {
        Ok(text(&self.send("Target.getTargetInfo", json!({"targetId": tid}), None)?["targetInfo"], "url"))
    }

    fn on_sign_in_page(&self, tid: &str) -> Result<bool> {
        Ok(engine::host_of(&self.url_of(tid)?).is_some_and(|(_, h)| h == "accounts.google.com"))
    }

    fn close_tab(&self, tid: &str, sid: &str) {
        if !sid.is_empty() {
            self.shared.state.lock().unwrap().events.retain(|e| e["sessionId"] != sid);
        }
        let _ = self.call("Target.closeTarget", json!({"targetId": tid}), None, 5.0, None);
    }

    /// Events not yet consumed (tests: none may be left behind).
    pub fn pending_events(&self) -> usize {
        self.shared.state.lock().unwrap().events.len()
    }

    // ── public ─────────────────────────────────────────────────────────

    /// Where url ends up after its redirects (in a hidden tab, closed again).
    pub fn resolve(&self, url: &str) -> Result<String> {
        let (tid, sid) = self.open(url, 30.0)?;
        let r = self.wait_event(|e| loaded(e, &sid), 30.0, Some(&self.stop)).and_then(|_| self.url_of(&tid));
        self.close_tab(&tid, &sid);
        r
    }

    /// Signed out, Google redirects to accounts.google.com or to the edu.google.com marketing
    /// page, so only "stayed on Classroom" counts.
    pub fn is_signed_in(&self) -> Result<bool> {
        Ok(engine::host_of(&self.resolve("https://classroom.google.com")?).is_some_and(|(_, h)| h == "classroom.google.com"))
    }

    /// Bytes start..=end of url as the download engine's answer. The request runs in a hidden tab
    /// parked on <origin>/robots.txt (one per site, kept for the session), so it is same-origin
    /// (no CORS) and the browser adds its own cookies.
    pub fn fetch(&self, url: &str, start: u64, end: u64, stop: Option<&Stop>) -> Result<Answer> {
        let origin = match url.split_once("://") {
            Some((scheme, rest)) => format!("{scheme}://{}", rest.split(['/', '?', '#']).next().unwrap_or_default()),
            None => String::new(),
        };
        let sid = {
            let mut tabs = self.fetch_tabs.lock().unwrap();
            if !tabs.contains_key(&origin) {
                let (tid, sid) = self.open(&format!("{origin}/robots.txt"), 30.0)?;
                self.wait_event(|e| loaded(e, &sid), 30.0, stop)?;
                let sid = if self.eval(&sid, "location.origin", 30.0, Some(&self.stop))? == origin.as_str() {
                    Some(sid)
                } else {
                    self.close_tab(&tid, &sid); // redirected off the site
                    None
                };
                tabs.insert(origin.clone(), sid);
            }
            tabs[&origin].clone()
        };
        let Some(sid) = sid else {
            return Ok(Answer { message: format!("can't open a page on {origin}"), ..Default::default() });
        };
        // a whole piece must arrive within this (≥ 3.4 KB/s for 2 MB): longer means a stalled connection
        let limit = paths::env_number("CLASSROOM_SYNC_BROWSER_TIMEOUT", 180.0).max(600.0);
        let expr = format!("({})({}, {start}, {end}, {})", fetch_js(), json!(url), (limit * 1000.0) as u64);
        let v = self.eval(&sid, &expr, limit + 15.0, stop)?;
        if v.is_null() {
            return Ok(Answer { message: "no answer from the page".into(), ..Default::default() });
        }
        let mut a: Answer = serde_json::from_value(v.clone())
            .unwrap_or_else(|e| Answer { message: format!("odd answer from the page: {e}"), ..Default::default() });
        if let Some(data) = v["data"].as_str() {
            match base64::engine::general_purpose::STANDARD.decode(data) {
                Ok(b) => a.data = Some(b),
                Err(e) => return Ok(Answer { message: format!("bad data from the page: {e}"), ..Default::default() }),
            }
        }
        Ok(a)
    }

    /// Fetch url into the staging folder → (file named by guid, suggested filename), or None
    /// when no download starts. Err(Refused) when Google answers with an error page (no access,
    /// quota) instead of the file; Err(NotSignedIn) on the sign-in page.
    pub fn download(&self, url: &str, stop: Option<&Stop>) -> Result<Got> {
        let start_timeout = paths::env_number("CLASSROOM_SYNC_BROWSER_TIMEOUT", 180.0);
        let max_time = paths::env_number("CLASSROOM_SYNC_BROWSER_MAX_TIME", 3600.0);
        let deadline = Instant::now() + secs(start_timeout);
        let (tid, sid) = self.open(url, start_timeout)?;
        let (mut guid, mut done) = (String::new(), false);
        let r = self.download_in(url, &tid, &sid, deadline, max_time, stop, &mut guid, &mut done);
        if !guid.is_empty() && !done {
            let _ = self.call("Browser.cancelDownload", json!({"guid": guid}), None, 5.0, None);
        }
        self.close_tab(&tid, &sid);
        r
    }

    #[allow(clippy::too_many_arguments)]
    fn download_in(&self, url: &str, tid: &str, sid: &str, deadline: Instant, max_time: f64, stop: Option<&Stop>,
                   guid: &mut String, done: &mut bool) -> Result<Got> {
        let mut hops = 0;
        let begin = loop {
            // a page loading instead of a download: sign-in, a warning or an error
            let left = deadline.saturating_duration_since(Instant::now()).as_secs_f64();
            let ev = self.wait_event(
                |e| loaded(e, sid) || (e["method"] == "Browser.downloadWillBegin" && e["params"]["frameId"] == tid),
                left,
                stop,
            )?;
            match ev {
                Some(ev) if !loaded(&ev, sid) => break ev,
                ev => {
                    if self.on_sign_in_page(tid)? {
                        return Err(Error::NotSignedIn(NOT_SIGNED_IN.into()));
                    }
                    if ev.is_none() {
                        return Ok(None);
                    }
                    let page = self.eval(sid, &page_state(), 30.0, Some(&self.stop))?;
                    let next = page["next"].as_str().unwrap_or_default();
                    if !next.is_empty() && hops < engine::MAX_HOPS && engine::same_site(next, url) {
                        hops += 1; // e.g. "Download anyway" on Drive's virus-scan warning
                        self.call("Page.navigate", json!({"url": next}), Some(sid), 30.0, Some(&self.stop))?;
                    } else if let Some(err) = page["error"].as_str().filter(|e| !e.is_empty()) {
                        return Err(Error::Refused(err.into()));
                    } else if let Some(status) = page["status"].as_u64().filter(|s| *s >= 400) {
                        let title = page["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("error page");
                        return Err(Error::Refused(format!("HTTP {status} ({title})")));
                    }
                    // an ordinary page may still start a download
                }
            }
        };
        *guid = text(&begin["params"], "guid");
        let g = guid.clone();
        let end = self.wait_event(|e| e["method"] == "Browser.downloadProgress" && e["params"]["guid"] == g.as_str(), max_time, stop)?;
        *done = end.is_some_and(|e| e["params"]["state"] == "completed");
        if !*done {
            return Ok(None);
        }
        Ok(Some((self.staging.join(&*guid), text(&begin["params"], "suggestedFilename"))))
    }
}

/// Waits for DevToolsActivePort, then connects without an Origin header → (reader, writer).
fn connect(port_file: &std::path::Path, proc: &mut dyn Process, stop: &Stop) -> Result<(WebSocket<TcpStream>, WebSocket<TcpStream>)> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let lines = loop {
        let text = std::fs::read_to_string(port_file).unwrap_or_default();
        let lines: Vec<String> = text.split_whitespace().map(String::from).collect();
        if lines.len() >= 2 {
            break lines;
        }
        if proc.exited() {
            return Err(Error::Setup(
                "The browser closed right after starting. Close every Classroom Sync browser window and try again.".into(),
            ));
        }
        stop.check()?;
        if Instant::now() > deadline {
            return Err(Error::Setup("The browser didn't start within 30 seconds.".into()));
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let port: u16 = lines[0].parse().map_err(|_| Error::Net(format!("odd DevToolsActivePort: {}", lines[0])))?;
    trace(&format!("Browser: DevTools on 127.0.0.1:{port}"));
    let stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let (reader, _) = tungstenite::client(format!("ws://127.0.0.1:{port}{}", lines[1]), stream)
        .map_err(|e| Error::Net(format!("can't connect to the browser: {e}")))?;
    reader.get_ref().set_read_timeout(None)?;
    let writer = WebSocket::from_raw_socket(reader.get_ref().try_clone()?, Role::Client, None);
    Ok((reader, writer))
}

fn read_loop(mut ws: WebSocket<TcpStream>, shared: &Shared) {
    while let Ok(msg) = ws.read() {
        let Message::Text(t) = msg else { continue };
        let Ok(v) = serde_json::from_str::<Value>(t.as_str()) else { continue };
        let mut st = shared.state.lock().unwrap();
        if let Some(id) = v["id"].as_u64() {
            st.results.insert(id, v);
        } else if WANTED_EVENTS.contains(&v["method"].as_str().unwrap_or_default()) && v["params"]["state"] != "inProgress" {
            st.events.push(v);
        }
        shared.cv.notify_all();
    }
    // the browser exited or close() ran
    shared.state.lock().unwrap().closed = true;
    shared.cv.notify_all();
}

impl Drop for Session {
    fn drop(&mut self) {
        let patience = if self.stop.is_set() { 2.0 } else { 10.0 }; // someone waits for Stop
        let _ = self.call("Browser.close", json!({}), None, patience / 2.0, None); // a clean exit flushes cookies to disk
        if let Ok(w) = self.writer.get_mut() {
            let _ = w.get_ref().shutdown(Shutdown::Both);
        }
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
        let p = self.proc.get_mut().unwrap();
        for attempt in 0..2 {
            let deadline = Instant::now() + secs(patience);
            while !p.exited() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            if p.exited() || attempt == 1 {
                break;
            }
            p.kill();
        }
        trace("Browser closed");
        let _ = std::fs::remove_dir_all(&self.staging);
    }
}

impl Browser for Session {
    fn download(&self, url: &str, stop: &Stop) -> Result<Got> {
        Session::download(self, url, Some(stop))
    }
    fn fetch(&self, url: &str, start: u64, end: u64, stop: &Stop) -> Result<Answer> {
        Session::fetch(self, url, start, end, Some(stop))
    }
    fn resolve(&self, url: &str) -> Result<String> {
        Session::resolve(self, url)
    }
    fn is_signed_in(&self) -> Result<bool> {
        Session::is_signed_in(self)
    }
}
