//! `<root>/.classroom-sync.json`: kept as plain JSON so every key the Python app wrote
//! (and any it may write after a rollback) survives a load/save.
//!
//! ```text
//! items:     { itemId: "Course/Materials/2026-09-01 Lecture 1" }
//! files:     { "<itemId>:<fileId>" | "<itemId>:sub:<fileId>" | "<fileId>" (old builds):
//!              { path, modifiedTime?, itemUpdateTime?, migrated? } }
//! failed:    { key: post or submission updateTime }      failed_at: { key: unix time }
//! ```

use serde::Serialize;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

pub const MANIFEST_NAME: &str = ".classroom-sync.json";

pub struct Manifest {
    pub path: PathBuf,
    pub data: Map<String, Value>,
}

impl Manifest {
    /// An unreadable manifest starts over empty, like the Python app.
    pub fn load(root: &Path) -> Self {
        let path = root.join(MANIFEST_NAME);
        let mut data = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| if let Value::Object(m) = v { Some(m) } else { None })
            .unwrap_or_default();
        for t in ["items", "files"] {
            if !data.get(t).is_some_and(Value::is_object) {
                data.insert(t.into(), Value::Object(Map::new()));
            }
        }
        Manifest { path, data }
    }

    /// Temp file, then rename (Python: `.classroom-sync.tmp` → replace).
    pub fn save(&self) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut buf = Vec::new();
        let mut ser = serde_json::Serializer::with_formatter(&mut buf, serde_json::ser::PrettyFormatter::with_indent(b" "));
        self.data.serialize(&mut ser).map_err(std::io::Error::other)?;
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, &buf)?;
        std::fs::rename(&tmp, &self.path)
    }

    /// The table, created if missing (`setdefault`).
    pub fn table(&mut self, name: &str) -> &mut Map<String, Value> {
        let v = self.data.entry(name).or_insert_with(|| Value::Object(Map::new()));
        if !v.is_object() {
            *v = Value::Object(Map::new());
        }
        v.as_object_mut().expect("object")
    }

    pub fn item_path(&self, id: &str) -> Option<String> {
        self.data.get("items")?.get(id)?.as_str().map(String::from)
    }

    /// Older builds keyed "files" by Drive file ID alone, so a file attached to two posts had one
    /// entry and was downloaded again on every sync. Re-key each entry to "<itemId>:<fileId>" of the
    /// post whose folder holds it; entries matching no folder are claimed later by [`entry`](Self::entry).
    pub fn migrate_keys(&mut self) {
        let mut folders: std::collections::HashMap<String, String> = Default::default();
        for (id, p) in self.table("items").iter() {
            if let Some(p) = p.as_str() {
                folders.insert(p.to_string(), id.clone());
            }
        }
        let files = self.table("files");
        let old: Vec<String> = files.keys().filter(|k| !k.contains(':')).cloned().collect();
        for fid in old {
            let path = files[&fid].get("path").and_then(Value::as_str).unwrap_or("").to_string();
            let mut dir = parent(&path);
            let iid = loop {
                if let Some(i) = folders.get(dir) {
                    break Some(i.clone());
                }
                if dir.is_empty() {
                    break None;
                }
                dir = parent(dir);
            };
            if let Some(iid) = iid {
                let mut e = files.remove(&fid).expect("listed");
                if let Value::Object(m) = &mut e {
                    m.insert("migrated".into(), Value::Bool(true));
                }
                files.entry(format!("{iid}:{fid}")).or_insert(e);
            }
        }
    }

    /// Entry under `key` ("<itemId>:<fileId>" or "<itemId>:sub:<fileId>"). An older build's entry
    /// under the bare file ID is moved to the first material key that asks for it.
    pub fn entry(&mut self, table: &str, key: &str, fid: &str) -> Option<&mut Value> {
        let t = self.table(table);
        if !t.contains_key(key) && t.contains_key(fid) && !key.contains(":sub:") {
            let mut v = t.remove(fid).expect("present");
            if table == "files"
                && let Value::Object(m) = &mut v {
                    m.insert("migrated".into(), Value::Bool(true));
                }
            t.insert(key.into(), v);
        }
        t.get_mut(key)
    }
}

/// POSIX parent of a relative path ("a/b/c" → "a/b", "a" → "").
fn parent(p: &str) -> &str {
    p.rfind('/').map_or("", |i| &p[..i])
}
