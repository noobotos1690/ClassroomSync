//! `%APPDATA%\ClassroomSync\settings.json`, shared with the Python app (`app.py` `Settings`).
//! Unknown and old keys are kept, so switching back to the Python app loses nothing.

use classroom_core::sync::mode_alias;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

pub fn defaults() -> Map<String, Value> {
    let v = json!({
        "output": classroom_core::paths::default_output_dir().to_string_lossy(),
        "export": "office",
        "announcements": false,
        "include_archived": false,
        "date_prefix": true,
        "sync_on_open": false,
        "download_method": "auto",   // auto | api | chromium
        "browser_path": "",          // chosen browser exe, "" = find one
        "signed_in_browser": "",     // browser name whose profile was last seen signed in
        "connections": 4,            // parallel requests per Drive file, 1-16
        "speed_limit": 0,            // KB/s for the whole sync, 0 = no limit
        "include_submissions": true,
        "include_drafts": false,
        "downloads_dir": "",         // the Python app's default-browser mode (dropped here, kept for it)
        "excluded_courses": [],      // unticked course IDs: new courses are ticked by default
        "theme": "system",           // system | light | dark (new; the Python app ignores it)
    });
    let Value::Object(m) = v else { unreachable!() };
    m
}

pub struct Settings {
    path: PathBuf,
    pub data: Map<String, Value>,
}

impl Settings {
    /// Defaults, overlaid with the saved file; an unreadable file means defaults (like Python).
    pub fn load(dir: &Path) -> Settings {
        let path = dir.join("settings.json");
        let saved: Map<String, Value> =
            std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let mut data = defaults();
        let had_method = saved.contains_key("download_method");
        let old_browser_mode = saved.get("browser_mode").is_some_and(|v| v.as_bool().unwrap_or(false));
        data.extend(saved);
        if !had_method && old_browser_mode {
            data.insert("download_method".into(), json!("browser")); // the old "Download through my web browser" box
        }
        let m = data["download_method"].as_str().unwrap_or("auto").to_lowercase();
        data.insert("download_method".into(), json!(mode_alias(&m))); // "edge", "browser" → "chromium"
        Settings { path, data }
    }

    pub fn str(&self, k: &str) -> String {
        match &self.data[k] {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            v => v.to_string(),
        }
    }

    pub fn bool(&self, k: &str) -> bool {
        self.data.get(k).and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn num(&self, k: &str) -> f64 {
        self.data.get(k).and_then(Value::as_f64).unwrap_or(0.0)
    }

    pub fn strings(&self, k: &str) -> Vec<String> {
        self.data.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default()
    }

    /// Set and save at once (indented JSON, written to a temp file and renamed: bug d4).
    pub fn set(&mut self, k: &str, v: Value) {
        self.data.insert(k.into(), v);
        let text = serde_json::to_string_pretty(&self.data).expect("serializable");
        let tmp = self.path.with_extension("json.tmp");
        let _ = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &self.path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).unwrap();
        let d = std::env::temp_dir().join(format!("cs-settings-{}", u64::from_le_bytes(b)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn python_file_is_read_and_kept() {
        let d = tmp();
        // the real file's shape: old browser_mode key, no submission keys
        std::fs::write(d.join("settings.json"), r#"{"download_method": "chromium", "connections": 16, "include_archived": true,
            "browser_mode": true, "excluded_courses": ["c9"], "something_new": 1}"#).unwrap();
        let mut s = Settings::load(&d);
        assert_eq!((s.str("download_method"), s.num("connections"), s.bool("include_archived")), ("chromium".into(), 16.0, true));
        assert!(s.bool("include_submissions") && !s.bool("include_drafts"));
        assert_eq!((s.str("theme"), s.strings("excluded_courses")), ("system".into(), vec!["c9".to_string()]));
        s.set("theme", json!("dark"));
        let saved: Map<String, Value> = serde_json::from_slice(&std::fs::read(d.join("settings.json")).unwrap()).unwrap();
        assert_eq!((saved["browser_mode"].clone(), saved["something_new"].clone(), saved["theme"].clone()), (json!(true), json!(1), json!("dark")));
        assert!(!d.join("settings.json.tmp").exists());
    }

    #[test]
    fn old_mode_names_and_a_broken_file() {
        let d = tmp();
        std::fs::write(d.join("settings.json"), r#"{"browser_mode": true}"#).unwrap();
        assert_eq!(Settings::load(&d).str("download_method"), "chromium"); // browser (D1) → chromium
        std::fs::write(d.join("settings.json"), r#"{"download_method": "Edge"}"#).unwrap();
        assert_eq!(Settings::load(&d).str("download_method"), "chromium");
        std::fs::write(d.join("settings.json"), "{not json").unwrap();
        assert_eq!(Settings::load(&d).str("download_method"), "auto");
    }
}
