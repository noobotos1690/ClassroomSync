//! cdp — Classroom Sync's built-in browser (port of `legacy-python/cdp_browser.py`).
//!
//! Downloads go through a dedicated, hidden profile of an installed Chromium-based browser
//! (Edge, Chrome, Brave, Chromium, Vivaldi), driven over the Chrome DevTools Protocol. For
//! accounts whose Workspace admin blocks the Drive API. The user signs in to Google once, by
//! hand, in a normal window on our own profile ([`sign_in`]); syncs then run that profile
//! headless with a localhost-only debugging port.
//!
//! Never bundles or downloads a browser, never touches the user's own profiles, and only uses
//! generic Chromium flags. Firefox can't be used (no CDP).

mod leftovers;
mod session;

pub use session::{Config, Process, Session, Spawn, sign_in_window, spawn};

use classroom_core::sync::{Browser, BrowserProvider};
use classroom_core::{Error, Result, Stop, paths};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const WIN_APP_PATHS: [&str; 5] = ["msedge.exe", "chrome.exe", "brave.exe", "chromium.exe", "vivaldi.exe"];
pub const WIN_DIRS: [(&str, &str); 5] = [
    (r"Microsoft\Edge", "msedge.exe"),
    (r"Google\Chrome", "chrome.exe"),
    (r"BraveSoftware\Brave-Browser", "brave.exe"),
    ("Chromium", "chrome.exe"), // Chromium for Windows ships chrome.exe
    ("Vivaldi", "vivaldi.exe"),
];
pub const LINUX_NAMES: [&str; 7] =
    ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "brave-browser", "microsoft-edge", "vivaldi"];
pub const MAC_APPS: [&str; 5] = ["Google Chrome", "Microsoft Edge", "Brave Browser", "Chromium", "Vivaldi"];
const FIREFOX: [&str; 4] = ["firefox", "librewolf", "waterfox", "floorp"];
pub const SIGN_IN_URL: &str = "https://accounts.google.com/ServiceLogin?continue=https://classroom.google.com";
pub const COMMON_FLAGS: [&str; 2] = ["--no-first-run", "--no-default-browser-check"];

fn install_hint(platform: &str) -> &'static str {
    match platform {
        "win32" => "Install one, for example in a terminal:\n    winget install Google.Chrome\n    winget install Hibbiki.Chromium\n\
                    or point the app to an installed one with “Choose browser…”.",
        "darwin" => "Install Google Chrome, Microsoft Edge, Brave or Chromium into /Applications.",
        _ => "Install Chromium or Google Chrome from your distribution, for example\n    sudo apt install chromium      (Debian)\n\
              \x20   sudo dnf install chromium      (Fedora)\n    sudo pacman -S chromium        (Arch)\n\
              Prefer a regular package over snap/flatpak: their sandbox can block the app's folders.",
    }
}

// ── discovery ─────────────────────────────────────────────────────────

/// What discovery asks the OS. Tests fake it ([`Os::real`] is the real one).
pub struct Os<'a> {
    /// "win32", "darwin" or "linux"
    pub platform: &'a str,
    pub exists: &'a dyn Fn(&str) -> bool,
    /// Windows registry App Paths for an exe name, HKCU before HKLM
    pub app_paths: &'a dyn Fn(&str) -> Vec<String>,
    /// an executable on PATH
    pub which: &'a dyn Fn(&str) -> Option<String>,
    pub var: &'a dyn Fn(&str) -> Option<String>,
}

impl Os<'static> {
    pub fn real() -> Os<'static> {
        Os {
            platform: if cfg!(windows) { "win32" } else if cfg!(target_os = "macos") { "darwin" } else { "linux" },
            exists: &|p| Path::new(p).is_file(),
            app_paths: &app_paths,
            which: &which,
            var: &|k| std::env::var(k).ok(),
        }
    }
}

#[cfg(windows)]
fn app_paths(exe: &str) -> Vec<String> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let key: Vec<u16> =
        format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe}").encode_utf16().chain([0]).collect();
    let mut out = Vec::new();
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let mut buf = vec![0u16; 4096];
        let mut size = (buf.len() * 2) as u32;
        // SAFETY: key is NUL-terminated; buf holds `size` bytes.
        let r = unsafe {
            RegGetValueW(hive, key.as_ptr(), std::ptr::null(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size)
        };
        if r == 0 {
            let n = (size as usize / 2).saturating_sub(1); // without the NUL
            out.push(String::from_utf16_lossy(&buf[..n]).trim_matches('"').to_string());
        }
    }
    out
}

#[cfg(not(windows))]
fn app_paths(_: &str) -> Vec<String> {
    Vec::new()
}

fn which(name: &str) -> Option<String> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

fn candidates(os: &Os) -> Vec<String> {
    match os.platform {
        "win32" => {
            let bases: Vec<String> =
                ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"].iter().filter_map(|v| (os.var)(v)).filter(|b| !b.is_empty()).collect();
            let mut out: Vec<String> = WIN_APP_PATHS.iter().flat_map(|exe| (os.app_paths)(exe)).collect();
            for (vendor, exe) in WIN_DIRS {
                out.extend(bases.iter().map(|b| format!("{}\\{vendor}\\Application\\{exe}", b.trim_end_matches('\\'))));
            }
            out
        }
        "darwin" => MAC_APPS.iter().map(|a| format!("/Applications/{a}.app/Contents/MacOS/{a}")).collect(),
        _ => {
            let mut found: Vec<String> = LINUX_NAMES.iter().filter_map(|n| (os.which)(n)).collect();
            found.sort_by_key(|p| sandboxed(p)); // regular packages before snap/flatpak (stable sort)
            found
        }
    }
}

/// Snap/flatpak build, or a wrapper script that runs one: its sandbox may block our folders.
pub fn sandboxed(exe: &str) -> bool {
    let real = std::fs::canonicalize(exe).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| exe.to_string());
    if [exe, real.as_str()].iter().any(|p| {
        let p = p.replace('\\', "/");
        p.contains("/snap/") || p.contains("flatpak")
    }) {
        return true;
    }
    let mut head = [0u8; 4096];
    let n = std::fs::File::open(&real).and_then(|mut f| std::io::Read::read(&mut f, &mut head)).unwrap_or(0);
    let head = &head[..n];
    let has = |s: &[u8]| head.windows(s.len()).any(|w| w == s);
    head.starts_with(b"#!") && (has(b"/snap/") || has(b"flatpak run"))
}

fn file(exe: &str) -> String {
    let l = exe.to_lowercase().replace('\\', "/");
    l.rsplit('/').next().unwrap_or_default().to_string()
}

/// Short name for the profile folder: edge, chrome, brave, chromium, vivaldi, or the exe name.
pub fn browser_name(exe: &str) -> String {
    if exe.to_lowercase().contains("chromium") {
        return "chromium".into();
    }
    let f = file(exe);
    for key in ["edge", "brave", "vivaldi", "chrome"] {
        if f.contains(key) {
            return key.into();
        }
    }
    let stem = f.rfind('.').map_or(f.as_str(), |i| &f[..i]);
    let mut out = String::new();
    for c in stem.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c)
        } else if !out.ends_with('-') {
            out.push('-')
        }
    }
    let out = out.trim_matches('-');
    if out.is_empty() { "browser".into() } else { out.into() }
}

/// Name of a browser the user picked; refuses Firefox (it has no CDP).
pub fn check_browser(exe: &str) -> Result<String> {
    if FIREFOX.iter().any(|k| file(exe).contains(k)) {
        return Err(Error::Setup(format!(
            "{exe} is Firefox, which has no Chrome DevTools Protocol.\n\n\
             Choose a Chromium-based browser: Edge, Chrome, Brave, Chromium or Vivaldi."
        )));
    }
    Ok(browser_name(exe))
}

/// (name, exe) of the Chromium-based browser to use: CLASSROOM_SYNC_BROWSER_PATH, then the app's
/// "browser_path" setting (`preferred`), then the first one installed. Err(NoBrowser) if none.
pub fn find_browser_in(os: &Os, preferred: &str) -> Result<(String, String)> {
    for p in [(os.var)("CLASSROOM_SYNC_BROWSER_PATH").unwrap_or_default(), preferred.to_string()] {
        let p = p.trim().trim_matches('"');
        if !p.is_empty() && (os.exists)(p) {
            return Ok((check_browser(p)?, p.to_string()));
        }
    }
    for p in candidates(os) {
        if (os.exists)(&p) && !FIREFOX.iter().any(|k| file(&p).contains(k)) {
            // App Paths can outlive an uninstall: hence the exists check
            return Ok((browser_name(&p), p));
        }
    }
    Err(Error::NoBrowser(format!(
        "No Chromium-based browser (Edge, Chrome, Brave, Chromium or Vivaldi) was found.\n\n{}",
        install_hint(os.platform)
    )))
}

pub fn find_browser(preferred: &str) -> Result<(String, String)> {
    find_browser_in(&Os::real(), preferred)
}

/// Our own profile, one per browser (profiles aren't portable across browsers); "" = all of them.
/// Never the user's profile; Chromium 136+ also ignores --remote-debugging-port on the default one.
pub fn profile_dir(name: &str) -> PathBuf {
    let d = paths::config_dir().join("browser-profile");
    if name.is_empty() { d } else { d.join(name) }
}

/// Sign-in for downloads: shows a window on our profile, waits until the user has closed it (at
/// most `wait`), then asks a hidden browser whether Google knows them now.
pub fn sign_in(preferred: &str, stop: &Stop, wait: Duration) -> Result<bool> {
    let cfg = Config::new(&find_browser(preferred)?.1);
    let closed = sign_in_window(&cfg, &spawn, stop, wait)?;
    let ok = Session::start(&cfg, &spawn, stop)?.is_signed_in()?;
    if !ok && !closed {
        return Err(Error::Setup(format!(
            "Sign-in timed out.\n\nTry again, and finish signing in within {} minutes.",
            wait.as_secs() / 60
        )));
    }
    Ok(ok)
}

/// At startup: closes browsers an earlier run left behind on our profiles (never the user's own).
pub fn close_leftovers(preferred: &str) {
    for d in std::fs::read_dir(profile_dir("")).into_iter().flatten().flatten() {
        leftovers::close(&d.path(), preferred, false);
    }
}

/// The Syncer's way in: finds the browser and starts hidden sessions.
pub struct Cdp;

impl BrowserProvider for Cdp {
    fn find(&self, preferred: &str) -> Result<(String, String)> {
        find_browser(preferred)
    }
    fn sandboxed(&self, exe: &str) -> bool {
        sandboxed(exe)
    }
    fn start(&self, exe: &str, stop: &Stop) -> Result<Box<dyn Browser>> {
        Ok(Box::new(Session::start(&Config::new(exe), &spawn, stop)?))
    }
}
