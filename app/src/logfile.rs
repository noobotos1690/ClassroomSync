//! `%APPDATA%\ClassroomSync\sync.log`: every log line with a timestamp, kept to about 1 MB
//! (the previous megabyte stays in `sync.log.old`). New: the Python app has no log file.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const LIMIT: u64 = 1 << 20;

pub struct LogFile {
    path: PathBuf,
    file: Mutex<Option<(File, u64)>>,
    limit: u64,
}

impl LogFile {
    pub fn open(dir: &Path) -> LogFile {
        Self::with_limit(dir, LIMIT)
    }

    pub fn with_limit(dir: &Path, limit: u64) -> LogFile {
        let path = dir.join("sync.log");
        let file = Mutex::new(Self::reopen(&path));
        LogFile { path, file, limit }
    }

    fn reopen(path: &Path) -> Option<(File, u64)> {
        let f = OpenOptions::new().create(true).append(true).open(path).ok()?;
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        Some((f, len))
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends `text` (one or more lines), each line stamped. Errors are ignored: logging must
    /// never stop a sync.
    pub fn write(&self, text: &str) {
        let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let mut out = String::new();
        for line in text.split('\n') {
            out.push_str(&format!("{stamp}  {line}\r\n"));
        }
        let mut g = self.file.lock().unwrap();
        if g.as_ref().is_some_and(|(_, len)| *len >= self.limit) {
            *g = None; // close before renaming (Windows)
            let _ = std::fs::rename(&self.path, self.path.with_extension("log.old"));
            *g = Self::reopen(&self.path);
        }
        if let Some((f, len)) = g.as_mut()
            && f.write_all(out.as_bytes()).is_ok()
        {
            *len += out.len() as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_and_keeps_one_old_file() {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).unwrap();
        let d = std::env::temp_dir().join(format!("cs-log-{}", u64::from_le_bytes(b)));
        std::fs::create_dir_all(&d).unwrap();
        let log = LogFile::with_limit(&d, 100);
        log.write("first line\nsecond line");
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("  first line\r\n") && text.ends_with("  second line\r\n"), "{text}");
        assert_eq!(text.lines().count(), 2);
        for i in 0..20 {
            log.write(&format!("line {i}"));
        }
        assert!(std::fs::metadata(log.path()).unwrap().len() < 200);
        let old = std::fs::read_to_string(d.join("sync.log.old")).unwrap();
        assert!(old.contains("line "));
        assert!(std::fs::read_to_string(log.path()).unwrap().contains("line 19"));
    }
}
