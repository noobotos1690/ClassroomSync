//! Folders and environment: `%APPDATA%\ClassroomSync`, the real Desktop, `.env` files.

use std::env;
use std::path::PathBuf;

pub const APP_NAME: &str = "ClassroomSync";

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// `%APPDATA%\ClassroomSync` (Linux: `$XDG_CONFIG_HOME/ClassroomSync`), created if missing.
/// Read from the environment variables like the Python app, so tests can point it elsewhere.
pub fn config_dir() -> PathBuf {
    let base = if cfg!(windows) {
        env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home().join("AppData").join("Roaming"))
    } else {
        env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config"))
    };
    let d = base.join(APP_NAME);
    let _ = std::fs::create_dir_all(&d);
    d
}

/// The real Desktop, including OneDrive-redirected or moved ones (`O:\Desktop`).
pub fn desktop_dir() -> PathBuf {
    dirs::desktop_dir().unwrap_or_else(|| home().join("Desktop"))
}

pub fn default_output_dir() -> PathBuf {
    desktop_dir().join("Classroom")
}

/// The user's credentials.json in the config dir.
pub fn client_secrets_path() -> Option<PathBuf> {
    let p = config_dir().join("credentials.json");
    p.exists().then_some(p)
}

/// Loads `.env` files without overriding variables that are already set, so the precedence is
/// real environment > `%APPDATA%\ClassroomSync\.env` > `.env` next to the exe > settings > default.
/// Call once at startup, before any thread starts.
pub fn load_dotenv() {
    let mut files = vec![config_dir().join(".env")];
    if let Some(dir) = env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)) {
        files.push(dir.join(".env"));
    }
    for f in files {
        let _ = dotenvy::from_path(&f);
    }
}

/// A number from the environment; empty or junk → `default` (Python `env_number`).
pub fn env_number(name: &str, default: f64) -> f64 {
    env::var(name).ok().and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(default)
}
