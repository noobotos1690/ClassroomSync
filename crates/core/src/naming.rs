//! Names, times and small Python-compatible helpers (sanitize, parse_time, pathlib suffix...).
//! Everything here must give the same answers as the Python app: folder and file names
//! decide whether an existing synced folder is reused.

use chrono::{DateTime, Local, Utc};
use std::path::Path;

const WIN_RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
    "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Python's `str.isspace()` (what `\s` and `strip()` use).
pub fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

pub fn py_strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// Keep the Classroom title, replacing only characters the filesystem rejects
/// (with look-alikes, so the name still reads the same). Port of `sanitize()`.
pub fn sanitize(name: &str, max_len: usize, windows: bool) -> String {
    let swapped: String = name
        .chars()
        .map(|c| {
            let c = if windows {
                match c {
                    ':' => '꞉',
                    '?' => '？',
                    '*' => '＊',
                    '"' => '”',
                    '<' => '‹',
                    '>' => '›',
                    '|' => '｜',
                    '\\' => '⧵',
                    '/' => '⁄',
                    c => c,
                }
            } else if c == '/' {
                '⁄'
            } else {
                c
            };
            if (c as u32) < 0x20 { ' ' } else { c }
        })
        .collect();
    let collapsed = swapped.split(is_py_space).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ");
    let cut: String = collapsed.chars().take(max_len).collect();
    let mut out = cut.trim_end_matches(['.', ' ']).to_string();
    if out.is_empty() {
        out = "untitled".into();
    }
    if windows && WIN_RESERVED.contains(&out.split('.').next().unwrap_or("").to_uppercase().as_str()) {
        out.insert(0, '_');
    }
    out
}

/// RFC 3339 → UTC; missing or unreadable → now (Python: `parse_time(None)`).
pub fn parse_time(ts: Option<&str>) -> DateTime<Utc> {
    ts.filter(|s| !s.is_empty())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(Utc::now)
}

/// "YYYY-MM-DD HH:MM" in local time.
pub fn local_minutes(t: DateTime<Utc>) -> String {
    t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string()
}

pub fn local_date(t: DateTime<Utc>) -> String {
    t.with_timezone(&Local).format("%Y-%m-%d").to_string()
}

/// Access and modification time (errors ignored, like Python's `set_mtime`).
pub fn set_mtime(path: &Path, when: DateTime<Utc>) {
    let t = std::time::UNIX_EPOCH + std::time::Duration::new(when.timestamp().max(0) as u64, when.timestamp_subsec_nanos());
    let _ = std::fs::set_times(path, std::fs::FileTimes::new().set_accessed(t).set_modified(t));
}

fn last_component(name: &str) -> &str {
    let seps: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    name.rsplit(seps).next().unwrap_or(name)
}

/// pathlib `PurePath.suffix` (Python 3.13): ".pdf", "" for "a." / ".bashrc" / "noext".
pub fn py_suffix(name: &str) -> &str {
    let n = last_component(name);
    match n.rfind('.') {
        Some(i) if i > 0 && i < n.len() - 1 => &n[i..],
        _ => "",
    }
}

/// pathlib `PurePath.stem`.
pub fn py_stem(name: &str) -> &str {
    let n = last_component(name);
    match n.rfind('.') {
        Some(i) if i > 0 && i < n.len() - 1 => &n[..i],
        _ => n,
    }
}

/// `os.path.splitext` (ntpath on Windows: both separators; leading dots aren't an extension).
pub fn splitext(p: &str, windows: bool) -> (&str, &str) {
    let sep = if windows { p.rfind(['/', '\\']) } else { p.rfind('/') };
    let start = sep.map_or(0, |i| i + 1);
    match p.rfind('.') {
        Some(dot) if dot >= start && p[start..dot].chars().any(|c| c != '.') => (&p[..dot], &p[dot..]),
        _ => (p, ""),
    }
}

/// Python `str.title()` for browser names ("brave" → "Brave").
pub fn py_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_letter = false;
    for c in s.chars() {
        if prev_letter { out.extend(c.to_lowercase()) } else { out.extend(c.to_uppercase()) }
        prev_letter = c.is_alphabetic();
    }
    out
}

/// `urllib.parse.quote(s)` (safe="/").
pub fn quote(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~/".contains(&b) {
            out.push(b as char)
        } else {
            out.push_str(&format!("%{b:02X}"))
        }
    }
    out
}

/// Query-string value encoding (`quote(s, safe="")`).
pub fn quote_all(s: &str) -> String {
    quote(s).replace('/', "%2F")
}

/// `urllib.parse.unquote` (UTF-8, invalid bytes replaced).
pub fn unquote(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Python `format(x, "g")`: 6 significant digits, no trailing zeros ("8", "9.5", "1.23457e+06").
pub fn fmt_g(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    if !x.is_finite() {
        return if x.is_nan() { "nan".into() } else if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let sci = format!("{x:.5e}");
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    fn trim(s: &str) -> String {
        if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s.to_string() }
    }
    if !(-4..6).contains(&exp) {
        format!("{}e{}{:02}", trim(mant), if exp < 0 { '-' } else { '+' }, exp.abs())
    } else {
        trim(&format!("{:.*}", (5 - exp).max(0) as usize, x))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_helpers() {
        assert_eq!((py_suffix("a.pdf"), py_stem("a.pdf")), (".pdf", "a"));
        assert_eq!((py_suffix("a."), py_suffix(".bashrc"), py_suffix("noext")), ("", "", ""));
        assert_eq!(py_stem("main (2).cpp"), "main (2)");
        assert_eq!(splitext("Report draft", true), ("Report draft", ""));
        assert_eq!(splitext("main.cpp", true), ("main", ".cpp"));
        assert_eq!(splitext("foo.", true), ("foo", "."));
        assert_eq!(splitext("..bashrc", true), ("..bashrc", ""));
        assert_eq!(splitext("a.b/c", true), ("a.b/c", ""));
        assert_eq!(splitext("Lab 1/2.cpp", true), ("Lab 1/2", ".cpp"));
        assert_eq!(py_title("brave"), "Brave");
        assert_eq!(quote("student@ewu.edu.bd"), "student%40ewu.edu.bd");
        assert_eq!(unquote("%C3%A9t%C3%A9.pdf"), "été.pdf");
        for (x, want) in [(8.0, "8"), (9.5, "9.5"), (10.0, "10"), (1234567.0, "1.23457e+06"),
                          (0.1234567, "0.123457"), (0.00001, "1e-05"), (100.0, "100"), (-2.5, "-2.5")] {
            assert_eq!(fmt_g(x), want, "{x}");
        }
    }
}
