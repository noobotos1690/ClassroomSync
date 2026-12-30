//! classroom_core — engine that mirrors Google Classroom courses to local folders.
//!
//! ```text
//! <root>/<Course name>/Materials/<YYYY-MM-DD Title>/<attachments>, _info.md
//! <root>/<Course name>/Assignments/<YYYY-MM-DD Title>/<attachments>, _info.md
//! <root>/<Course name>/Assignments/<YYYY-MM-DD Title>/Turned in/<my own files>
//! <root>/<Course name>/Announcements/...         (optional)
//! ```
//! Rust port of `legacy-python/classroom_core.py` + `download_engine.py`. No GUI, no browser code:
//! the built-in browser comes in through the [`sync::BrowserProvider`] trait (crate `cdp`).

pub mod auth;
pub mod engine;
pub mod google;
pub mod manifest;
pub mod naming;
pub mod paths;
pub mod sync;

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub use sync::{Options, Stats, Syncer};

/// Everything that can stop a step. `Setup`-like variants are things the user must fix.
#[derive(Debug)]
pub enum Error {
    /// Something the user must fix (missing credentials file, sign-in failed...).
    Setup(String),
    /// The Workspace admin disabled Drive API access for third-party apps.
    DriveBlocked(String),
    /// Google sent the built-in browser's profile to the sign-in page.
    NotSignedIn(String),
    /// No Chromium-based browser is installed.
    NoBrowser(String),
    /// Stop was pressed.
    Cancelled,
    /// The server said no to a file (no access, quota page): retrying now won't help.
    Refused(String),
    /// A Google API error answer.
    Api(google::ApiError),
    /// Network trouble (no answer, TLS, reset...).
    Net(String),
    Io(std::io::Error),
}

impl Error {
    /// SetupError and its subclasses in the Python app.
    pub fn is_setup(&self) -> bool {
        matches!(self, Error::Setup(_) | Error::DriveBlocked(_) | Error::NotSignedIn(_) | Error::NoBrowser(_))
    }

    /// Ends a whole sync (prefetch threads stop taking new work).
    pub fn is_fatal(&self) -> bool {
        self.is_setup() || matches!(self, Error::Cancelled)
    }

    /// Type name for "ERROR: <Type>: <message>" lines.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::Setup(_) => "SetupError",
            Error::DriveBlocked(_) => "DriveBlocked",
            Error::NotSignedIn(_) => "NotSignedIn",
            Error::NoBrowser(_) => "NoBrowser",
            Error::Cancelled => "SyncCancelled",
            Error::Refused(_) => "Refused",
            Error::Api(_) => "HttpError",
            Error::Net(_) => "NetworkError",
            Error::Io(_) => "OSError",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Setup(m) | Error::DriveBlocked(m) | Error::NotSignedIn(m) | Error::NoBrowser(m)
            | Error::Refused(m) | Error::Net(m) => f.write_str(m),
            Error::Cancelled => f.write_str("cancelled"),
            Error::Api(e) => e.fmt(f),
            Error::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Log sink shared with worker threads.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

static TRACE: std::sync::OnceLock<Log> = std::sync::OnceLock::new();

/// Where [`trace`] lines go (the app: sync.log). Without it they are dropped.
pub fn set_trace(log: Log) {
    let _ = TRACE.set(log);
}

/// One technical step for the log file. Never pass tokens, codes, client secrets or a URL's query.
pub fn trace(line: &str) {
    if let Some(log) = TRACE.get() {
        log(line);
    }
}

/// The Stop button: checked between items, files and download pieces.
#[derive(Clone, Default, Debug)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst)
    }
    pub fn clear(&self) {
        self.0.store(false, Ordering::SeqCst)
    }
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
    pub fn check(&self) -> Result<()> {
        if self.is_set() { Err(Error::Cancelled) } else { Ok(()) }
    }
    /// Sleep `secs`, waking every 0.5 s for Stop; Err(Cancelled) if Stop is set at the end
    /// (download_engine._sleep).
    pub fn sleep(&self, secs: f64) -> Result<()> {
        let end = Instant::now() + Duration::from_secs_f64(secs.max(0.0));
        while !self.is_set() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(500)));
        }
        self.check()
    }
}
