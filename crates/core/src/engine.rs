//! Segmented, resumable downloads with limits (built-in browser mode). Port of download_engine.py.
//!
//! One file is cut into pieces that several connections fetch at once: a free connection takes
//! the next missing piece, so all of them stay busy until the end. Finished pieces are recorded
//! in a resume state beside the part file, so a Stop, a crash or a dropped network continues where
//! it left off on the next sync. A token bucket caps the speed of the whole sync, and a failed
//! request is retried at once, then after 1, 2, 4… seconds.
//!
//! The ideas follow Mister Download Manager's engine (GPL-3.0): nothing was copied or translated.
//! The transport is a callable, so this module never sees cookies.

use crate::{Error, Log, Result, Stop};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

pub const PIECE: u64 = 2 << 20; // bytes per request
pub const MAX_CONNECTIONS: usize = 16;
#[cfg(not(test))]
const BACKOFF: &[f64] = &[0.0, 1.0, 2.0, 4.0, 8.0, 16.0]; // seconds before each retry of one request
#[cfg(test)]
const BACKOFF: &[f64] = &[0.0, 0.0, 0.0];
pub const MAX_HOPS: usize = 3; // Drive pages followed on the way to a file
const REFUSED: [u16; 4] = [401, 403, 404, 410]; // the server won't give this file
pub const KEEP_DAYS: f64 = 30.0; // unfinished downloads untouched this long are deleted
const STATE_VERSION: u32 = 1;

/// One range request's answer (what `CDPSession.fetch` returns).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Answer {
    /// HTTP status (0: no answer, e.g. a network error)
    pub status: u16,
    /// the address after redirects
    pub url: String,
    /// Content-Range ("bytes 0-99/1234")
    pub range: String,
    pub etag: String,
    pub modified: String,
    /// Content-Disposition (the server's file name)
    pub disposition: String,
    /// Content-Type
    #[serde(rename = "type")]
    pub mime: String,
    /// the bytes of a 206 answer
    #[serde(skip)]
    pub data: Option<Vec<u8>>,
    /// an HTML page's way on to the file (Drive's "can't scan for viruses" form)
    pub next: Option<String>,
    /// an HTML page's error text (Drive's "too many users downloaded it" page)
    pub error: Option<String>,
    pub message: String,
    pub title: String,
}

/// fetch(url, start, end) → one range request.
pub type Fetch<'a> = dyn Fn(&str, u64, u64) -> Result<Answer> + Sync + 'a;

/// Token bucket shared by every connection of a sync. rate in bytes/s; 0 = unlimited.
/// Up to one second's budget builds up while nothing is fetched.
pub struct Limiter {
    pub rate: f64,
    state: Mutex<(f64, Instant)>,
}

impl Limiter {
    pub fn new(rate: f64) -> Self {
        Limiter { rate, state: Mutex::new((0.0, Instant::now())) }
    }

    pub fn take(&self, n: u64, stop: &Stop) -> Result<()> {
        if self.rate <= 0.0 {
            return Ok(());
        }
        let wait = {
            let mut s = self.state.lock().expect("limiter");
            let now = Instant::now();
            s.0 = (s.0 + now.duration_since(s.1).as_secs_f64() * self.rate).min(self.rate) - n as f64;
            s.1 = now;
            -s.0 / self.rate
        };
        stop.sleep(wait)
    }
}

/// call() until it succeeds: errors are retried after each BACKOFF pause; Refused and Stop aren't.
fn retry<T>(stop: &Stop, mut call: impl FnMut() -> Result<T>) -> Result<T> {
    let mut waits = BACKOFF.iter();
    loop {
        match call() {
            Ok(v) => return Ok(v),
            Err(e @ (Error::Cancelled | Error::Refused(_))) => return Err(e),
            Err(e) if e.is_setup() => return Err(e),
            Err(e) => match waits.next() {
                Some(w) => stop.sleep(*w)?,
                None => return Err(e),
            },
        }
    }
}

fn parse_range(a: &Answer) -> Option<(u64, u64, u64)> {
    let r = a.range.trim().strip_prefix("bytes ")?;
    let (span, total) = r.split_once('/')?;
    let (s, e) = span.split_once('-')?;
    Some((s.parse().ok()?, e.parse().ok()?, total.parse().ok()?))
}

fn version(a: &Answer) -> [String; 2] {
    [a.etag.clone(), a.modified.clone()]
}

/// The server's file name from Content-Disposition (`filename*` wins).
pub fn filename(disposition: &str) -> String {
    let low = disposition.to_ascii_lowercase();
    // filename*=charset'lang'value
    let mut from = 0;
    while let Some(i) = low[from..].find("filename*") {
        let at = from + i + "filename*".len();
        let rest = disposition[at..].trim_start();
        if let Some(v) = rest.strip_prefix('=') {
            let v = v.trim_start();
            let mut parts = v.splitn(3, '\'');
            if let (Some(cs), Some(_lang), Some(val)) = (parts.next(), parts.next(), parts.next())
                && !cs.is_empty() && cs.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-') {
                    let val = val.split(';').next().unwrap_or("").trim();
                    if !val.is_empty() {
                        return crate::naming::unquote(val);
                    }
                }
        }
        from = at;
    }
    // filename="..." | filename=value
    let mut from = 0;
    while let Some(i) = low[from..].find("filename") {
        let at = from + i + "filename".len();
        let rest = disposition[at..].trim_start();
        if let Some(v) = rest.strip_prefix('=') {
            let v = v.trim_start();
            if let Some(q) = v.strip_prefix('"')
                && let Some(end) = q.find('"') {
                    return q[..end].trim().to_string();
                }
            let val = v.split(';').next().unwrap_or("").trim();
            if !val.is_empty() {
                return val.to_string();
            }
        }
        from = at;
    }
    String::new()
}

/// (scheme, host), both lower-cased; None for a URL without "scheme://host".
pub fn host_of(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let auth = rest.split(['/', '?', '#']).next()?;
    let host = auth.rsplit('@').next()?;
    let host = if host.starts_with('[') { host.split(']').next()?.trim_start_matches('[') } else { host.split(':').next()? };
    (!host.is_empty()).then(|| (scheme.to_ascii_lowercase(), host.to_ascii_lowercase()))
}

/// Only follow a page to the same host or to Google's own (never a form off Drive).
pub fn same_site(next: &str, url: &str) -> bool {
    let (Some((scheme, a)), b) = (host_of(next), host_of(url).map(|x| x.1)) else { return false };
    (scheme == "http" || scheme == "https")
        && (Some(&a) == b.as_ref() || a.ends_with(".google.com") || a.ends_with(".googleusercontent.com"))
}

fn mb(n: f64) -> String {
    format!("{:.1} MB", n / 1048576.0)
}

struct Probe {
    url: String,
    total: u64,
    version: [String; 2],
    data: Vec<u8>,
    disposition: String,
}

/// The first piece, after following Drive's pages. None: the server doesn't take ranges.
fn probe(fetch: &Fetch, mut url: String, piece: u64, stop: &Stop) -> Result<Option<Probe>> {
    for _ in 0..=MAX_HOPS {
        let a = retry(stop, || fetch(&url, 0, piece - 1))?;
        if let Some(next) = a.next.as_ref().filter(|n| same_site(n, &url)) {
            url = next.clone();
            continue;
        }
        if let Some(err) = a.error {
            return Err(Error::Refused(err));
        }
        if REFUSED.contains(&a.status) {
            return Err(Error::Refused(format!("HTTP {}", a.status)));
        }
        let rng = parse_range(&a);
        if a.status != 206 || rng.is_none_or(|r| r.0 != 0) || a.data.is_none() {
            return Ok(None);
        }
        let version = version(&a);
        let url = if a.url.is_empty() { url } else { a.url };
        return Ok(Some(Probe { url, total: rng.expect("checked").2, version, data: a.data.unwrap_or_default(), disposition: a.disposition }));
    }
    Ok(None)
}

#[derive(Serialize, Deserialize, Default)]
struct State {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    url: String,
    #[serde(default)]
    total: u64,
    #[serde(default)]
    validators: Vec<String>,
    #[serde(default)]
    piece: u64,
    #[serde(default)]
    done: Vec<u64>,
}

pub struct Download<'a> {
    pub connections: usize,
    pub limiter: &'a Limiter,
    pub stop: &'a Stop,
    pub log: &'a Log,
    pub piece: u64,
}

/// Fetch url in pieces into `part_dir/<key>.part` → (finished file, the server's file name).
/// None when the server doesn't take ranges (download it another way). Errors: Refused,
/// Cancelled, or the last error; finished pieces are kept for the next try.
pub fn download(fetch: &Fetch, url: &str, key: &str, part_dir: &Path, o: Download) -> Result<Option<(PathBuf, String)>> {
    let mut piece = o.piece;
    if o.limiter.rate > 0.0 {
        piece = (o.limiter.rate as u64).clamp(64 << 10, piece.max(64 << 10)); // about a second of budget
    }
    let Some(first) = probe(fetch, url.to_string(), piece, o.stop)? else { return Ok(None) };
    let (url, total, ver, disposition) = (first.url.clone(), first.total, first.version.clone(), first.disposition.clone());
    std::fs::create_dir_all(part_dir)?;
    let part = part_dir.join(format!("{key}.part"));
    let state_file = part_dir.join(format!("{key}.json"));

    let saved: State = std::fs::read(&state_file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let same = saved.version == STATE_VERSION
        && saved.total == total
        && saved.validators == ver
        && saved.piece > 0
        && std::fs::metadata(&part).is_ok_and(|m| m.len() == total);
    let mut done: BTreeSet<u64> = BTreeSet::new();
    if same {
        piece = saved.piece;
        done.extend(saved.done);
    } else {
        File::create(&part)?.set_len(total)?;
    }
    let count = total.div_ceil(piece);
    if !done.is_empty() {
        let have = (done.len() as u64 * piece).min(total);
        (o.log)(&format!("    resuming at {}% ({} of {})", 100 * have / total.max(1), mb(have as f64), mb(total as f64)));
    }

    let state = Mutex::new((done, State { version: STATE_VERSION, url: url.clone(), total, validators: ver.to_vec(), piece, done: vec![] }));
    // bytes on disk first, so the state never claims what isn't there
    let save = |f: &File, i: u64| -> Result<()> {
        f.sync_data()?;
        let mut g = state.lock().expect("state");
        g.0.insert(i);
        g.1.done = g.0.iter().copied().collect();
        let tmp = state_file.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&g.1).expect("serializable"))?;
        std::fs::rename(&tmp, &state_file)?;
        Ok(())
    };

    {
        let mut f = OpenOptions::new().write(true).open(&part)?;
        let have0 = state.lock().expect("state").0.contains(&0);
        let n = piece.min(total) as usize;
        if !have0 && first.data.len() >= n {
            f.write_all(&first.data[..n])?;
            save(&f, 0)?;
        }
    }
    drop(first);
    let todo: Mutex<VecDeque<u64>> = {
        let g = state.lock().expect("state");
        Mutex::new((0..count).filter(|i| !g.0.contains(i)).collect())
    };
    let failed = AtomicBool::new(false); // the first error stops the other connections

    let get = |i: u64| -> Result<Vec<u8>> {
        let start = i * piece;
        let end = (start + piece).min(total) - 1;
        o.limiter.take(end - start + 1, o.stop)?;
        let a = fetch(&url, start, end)?;
        if REFUSED.contains(&a.status) {
            return Err(Error::Refused(format!("HTTP {}", a.status)));
        }
        let len = a.data.as_ref().map_or(0, Vec::len) as u64;
        if a.status != 206 || parse_range(&a) != Some((start, end, total)) || len != end - start + 1 || version(&a) != ver {
            return Err(Error::Net(format!("unexpected answer for bytes {start}-{end}: HTTP {} {}", a.status, a.message).trim().to_string()));
        }
        Ok(a.data.unwrap_or_default())
    };
    let worker = || -> Result<()> {
        let mut f = OpenOptions::new().write(true).open(&part)?;
        while !failed.load(Ordering::SeqCst) {
            let Some(i) = todo.lock().expect("todo").pop_front() else { return Ok(()) };
            let data = o.stop.check().and_then(|_| retry(o.stop, || get(i)));
            let data = match data {
                Ok(d) => d,
                Err(e) => {
                    failed.store(true, Ordering::SeqCst);
                    return Err(e);
                }
            };
            f.seek(SeekFrom::Start(i * piece))?;
            f.write_all(&data)?;
            save(&f, i)?;
        }
        Ok(())
    };

    let began = Instant::now();
    let left = todo.lock().expect("todo").len();
    let k = o.connections.min(MAX_CONNECTIONS).min(left).max(1);
    if left > 0 {
        let results: Vec<Result<()>> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..k).map(|_| s.spawn(worker)).collect();
            hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(Error::Net("download thread panicked".into())))).collect()
        });
        for r in results {
            r?; // the first worker's error
        }
    }
    let _ = std::fs::remove_file(&state_file);
    let took = began.elapsed().as_secs_f64();
    if total >= 8 << 20 && took > 0.0 {
        (o.log)(&format!("    ✓ {} in {:.0} s ({}/s, {k} connection(s))", mb(total as f64), took, mb(total as f64 / took)));
    }
    Ok(Some((part, filename(&disposition))))
}

/// Delete unfinished downloads nobody resumed for `days` (their posts may be gone).
pub fn prune(part_dir: &Path, days: f64) {
    let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs_f64(days * 86400.0)) else { return };
    for e in std::fs::read_dir(part_dir).into_iter().flatten().flatten() {
        if e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < cutoff) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    //! Port of tests/test_download_engine.py: an in-memory range server, no browser, no network.
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    const URL: &str = "https://drive.usercontent.google.com/download?id=f1&export=download&confirm=t";
    const KB: u64 = 1024;

    /// fetch(url, start, end) over `data`, answering like Drive's file host.
    struct FakeServer {
        data: Mutex<Vec<u8>>,
        etag: Mutex<String>,
        pages: HashMap<String, Answer>,
        calls: Mutex<Vec<(String, u64, std::thread::ThreadId)>>,
        fail: Mutex<HashMap<u64, u32>>, // start → how many times that request fails first
        stop_after: Mutex<Option<(usize, Stop)>>,
    }

    impl FakeServer {
        fn new(size: u64) -> Self {
            FakeServer {
                data: Mutex::new((0..size).map(|i| (i * 7 % 251) as u8).collect()),
                etag: Mutex::new("\"v1\"".into()),
                pages: HashMap::new(),
                calls: Mutex::new(vec![]),
                fail: Mutex::new(HashMap::new()),
                stop_after: Mutex::new(None),
            }
        }
        fn pages(mut self, url: &str, a: Answer) -> Self {
            self.pages.insert(url.into(), a);
            self
        }
        fn fetch(&self, url: &str, start: u64, end: u64) -> Result<Answer> {
            let n = {
                let mut c = self.calls.lock().unwrap();
                c.push((url.into(), start, std::thread::current().id()));
                c.len()
            };
            if let Some(left) = self.fail.lock().unwrap().get_mut(&start).filter(|l| **l > 0) {
                *left -= 1;
                return Err(Error::Net("connection reset".into()));
            }
            if let Some((after, stop)) = self.stop_after.lock().unwrap().as_ref() {
                if n >= *after {
                    stop.set();
                }
            }
            std::thread::sleep(Duration::from_millis(5));
            if let Some(p) = self.pages.get(url) {
                return Ok(p.clone());
            }
            let data = self.data.lock().unwrap();
            let end = end.min(data.len() as u64 - 1);
            Ok(Answer {
                status: 206,
                url: url.into(),
                range: format!("bytes {start}-{end}/{}", data.len()),
                etag: self.etag.lock().unwrap().clone(),
                disposition: "attachment; filename*=UTF-8''Lecture%201%20%E2%80%93%20Trees.pdf".into(),
                data: Some(data[start as usize..=end as usize].to_vec()),
                ..Default::default()
            })
        }
        fn pieces(&self, since: usize) -> Vec<u64> {
            self.calls.lock().unwrap()[since..].iter().map(|c| c.1).collect()
        }
    }

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("cs-engine-{}-{:x}", std::process::id(), rand_u64()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn rand_u64() -> u64 {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).unwrap();
        u64::from_le_bytes(b)
    }

    fn get(srv: &FakeServer, parts: &Path, connections: usize, stop: &Stop, limiter: &Limiter, piece: u64,
           log: &Log) -> Result<Option<(PathBuf, String)>> {
        let f = |u: &str, s: u64, e: u64| srv.fetch(u, s, e);
        download(&f, URL, "f1", parts, Download { connections, limiter, stop, log, piece })
    }
    fn quiet() -> Log {
        Arc::new(|_| {})
    }

    #[test]
    fn pieces_over_several_connections() {
        let (srv, parts) = (FakeServer::new(1024 * KB), tmp());
        let (path, name) = get(&srv, &parts, 4, &Stop::new(), &Limiter::new(0.0), 64 * KB, &quiet()).unwrap().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), *srv.data.lock().unwrap());
        assert_eq!(name, "Lecture 1 – Trees.pdf");
        let mut p = srv.pieces(0);
        p.sort();
        assert_eq!(p, (0..16).map(|i| i * 64 * KB).collect::<Vec<_>>()); // each piece once
        let threads: HashSet<_> = srv.calls.lock().unwrap()[1..].iter().map(|c| c.2).collect();
        assert!(threads.len() > 1, "pieces came over one connection only");
        assert!(!parts.join("f1.json").exists());
    }
    use std::collections::HashSet;

    #[test]
    fn resume_after_stop() {
        let (srv, parts, stop) = (FakeServer::new(1024 * KB), tmp(), Stop::new());
        *srv.stop_after.lock().unwrap() = Some((6, stop.clone()));
        assert!(matches!(get(&srv, &parts, 2, &stop, &Limiter::new(0.0), 64 * KB, &quiet()), Err(Error::Cancelled)));
        let state: State = serde_json::from_slice(&std::fs::read(parts.join("f1.json")).unwrap()).unwrap();
        assert!(state.done.len() >= 5, "{:?}", state.done);
        *srv.stop_after.lock().unwrap() = None;
        let before = srv.calls.lock().unwrap().len();
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let l2 = logs.clone();
        let log: Log = Arc::new(move |s| l2.lock().unwrap().push(s.into()));
        let (path, _) = get(&srv, &parts, 4, &Stop::new(), &Limiter::new(0.0), 64 * KB, &log).unwrap().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), *srv.data.lock().unwrap());
        let again: HashSet<u64> = srv.pieces(before)[1..].iter().copied().collect(); // after the probe
        assert!(state.done.iter().all(|i| !again.contains(&(i * 64 * KB))), "finished pieces fetched again");
        assert!(logs.lock().unwrap().iter().any(|l| l.trim().starts_with("resuming at")));
    }

    #[test]
    fn changed_file_starts_over() {
        let (srv, parts, stop) = (FakeServer::new(1024 * KB), tmp(), Stop::new());
        *srv.stop_after.lock().unwrap() = Some((6, stop.clone()));
        assert!(get(&srv, &parts, 4, &stop, &Limiter::new(0.0), 64 * KB, &quiet()).is_err());
        *srv.stop_after.lock().unwrap() = None;
        *srv.etag.lock().unwrap() = "\"v2\"".into();
        srv.data.lock().unwrap().reverse();
        let before = srv.calls.lock().unwrap().len();
        let (path, _) = get(&srv, &parts, 4, &Stop::new(), &Limiter::new(0.0), 64 * KB, &quiet()).unwrap().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), *srv.data.lock().unwrap());
        assert_eq!(srv.pieces(before).len(), 16); // every piece again (the probe is piece 0)
    }

    #[test]
    fn failed_requests_are_retried() {
        let (srv, parts) = (FakeServer::new(1024 * KB), tmp());
        srv.fail.lock().unwrap().insert(3 * 64 * KB, 2);
        let (path, _) = get(&srv, &parts, 4, &Stop::new(), &Limiter::new(0.0), 64 * KB, &quiet()).unwrap().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), *srv.data.lock().unwrap());
    }

    #[test]
    fn gives_up_and_keeps_finished_pieces() {
        let (srv, parts) = (FakeServer::new(1024 * KB), tmp());
        srv.fail.lock().unwrap().insert(5 * 64 * KB, 99);
        let err = get(&srv, &parts, 1, &Stop::new(), &Limiter::new(0.0), 64 * KB, &quiet()).unwrap_err();
        assert!(err.to_string().contains("connection reset"), "{err}");
        let state: State = serde_json::from_slice(&std::fs::read(parts.join("f1.json")).unwrap()).unwrap();
        assert_eq!(state.done, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn drive_pages() {
        let next = format!("{URL}&uuid=1");
        let srv = FakeServer::new(1024 * KB).pages(URL, Answer { status: 200, next: Some(next.clone()), ..Default::default() });
        let (path, _) = get(&srv, &tmp(), 4, &Stop::new(), &Limiter::new(0.0), 64 * KB, &quiet()).unwrap().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), *srv.data.lock().unwrap());
        assert_eq!(srv.calls.lock().unwrap()[1].0, next); // "can't scan for viruses" → its form, then the file
        let quota = "Too many users have viewed or downloaded this file recently.";
        let srv = FakeServer::new(KB).pages(URL, Answer { status: 200, error: Some(quota.into()), ..Default::default() });
        assert!(matches!(get(&srv, &tmp(), 4, &Stop::new(), &Limiter::new(0.0), 64 * KB, &quiet()), Err(Error::Refused(m)) if m.contains("Too many users")));
        let srv = FakeServer::new(KB).pages(URL, Answer { status: 403, ..Default::default() });
        assert!(matches!(get(&srv, &tmp(), 4, &Stop::new(), &Limiter::new(0.0), 64 * KB, &quiet()), Err(Error::Refused(m)) if m == "HTTP 403"));
        // not followed off Google, a full answer (no ranges) and no answer → download another way
        for a in [Answer { status: 200, next: Some("https://evil.example/x".into()), ..Default::default() },
                  Answer { status: 200, ..Default::default() }, Answer::default()] {
            let srv = FakeServer::new(KB).pages(URL, a);
            assert!(get(&srv, &tmp(), 4, &Stop::new(), &Limiter::new(0.0), 64 * KB, &quiet()).unwrap().is_none());
        }
        assert!(!same_site("javascript:alert(1)", URL));
        assert!(same_site("https://doc-0g-docs.googleusercontent.com/x", URL));
    }

    #[test]
    fn speed_limit() {
        let srv = FakeServer::new(384 * KB);
        let t = Instant::now();
        // pieces shrink to a second's budget (256 KB): the probe, then one that waits 0.5 s
        get(&srv, &tmp(), 4, &Stop::new(), &Limiter::new((256 * KB) as f64), PIECE, &quiet()).unwrap().unwrap();
        assert!(t.elapsed().as_secs_f64() >= 0.4);
        assert_eq!(srv.pieces(0), vec![0, 256 * KB]);
    }

    #[test]
    fn stop_while_waiting_for_the_limit() {
        let stop = Stop::new();
        let s2 = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            s2.set()
        });
        let t = Instant::now();
        assert!(matches!(Limiter::new(KB as f64).take(100 * KB, &stop), Err(Error::Cancelled)));
        assert!(t.elapsed().as_secs_f64() < 1.5);
    }

    #[test]
    fn content_disposition_names() {
        for (h, want) in [("attachment; filename=\"notes.pdf\"", "notes.pdf"), ("attachment; filename=plain.docx", "plain.docx"),
                          ("attachment; filename=\"x.pdf\"; filename*=UTF-8''%C3%A9t%C3%A9.pdf", "été.pdf"), ("", "")] {
            assert_eq!(filename(h), want, "{h}");
        }
    }

    #[test]
    fn prune_old_parts() {
        let parts = tmp();
        let (old, new) = (parts.join("old.part"), parts.join("new.part"));
        std::fs::write(&old, b"x").unwrap();
        std::fs::write(&new, b"x").unwrap();
        let t = SystemTime::now() - Duration::from_secs(31 * 86400);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(t).unwrap();
        prune(&parts, KEEP_DAYS);
        assert_eq!((old.exists(), new.exists()), (false, true));
    }
}
