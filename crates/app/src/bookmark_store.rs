//! Bookmarks kept per file across sessions (`bookmarks.json` next to
//! `settings.json`), for files reopened after their tab was closed:
//! sessions already keep the bookmarks of the open tabs.
//!
//! Entries are keyed by the file's path and carry a fingerprint (size and
//! a hash of its first bytes). A different head means another file now
//! lives at that path and the entry is dropped; a different size only
//! means it changed, and the bookmarks go back on their text
//! ([`crate::bookmarks::Bookmarks::restore`]). Entries older than the
//! configured number of days are forgotten; the store is bounded.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::bookmarks::SavedBookmark;

/// Files remembered at most (the oldest are dropped).
pub const MAX_FILES: usize = 1000;
/// Bookmarks remembered per file at most.
pub const MAX_PER_FILE: usize = 10_000;
/// Bytes of the head of the file hashed into the fingerprint.
const HEAD_BYTES: u64 = 4096;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    pub len: u64,
    /// SHA-256 (hex, first 16 bytes) of the first 4 KB.
    pub head: String,
}

impl Fingerprint {
    pub fn of(path: &Path) -> Option<Fingerprint> {
        let mut f = fs::File::open(path).ok()?;
        let len = f.metadata().ok()?.len();
        let mut buf = Vec::new();
        f.by_ref().take(HEAD_BYTES).read_to_end(&mut buf).ok()?;
        let h = Sha256::digest(&buf);
        let head = h[..16].iter().map(|b| format!("{b:02x}")).collect();
        Some(Fingerprint { len, head })
    }

    /// The head hash only depends on the first 4 KB: a file that only grew
    /// past them (a log) keeps it.
    fn same_file(&self, other: &Fingerprint) -> bool {
        self.head == other.head || (self.len < HEAD_BYTES && other.len > self.len)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub fp: Fingerprint,
    /// Seconds since the epoch of the last save.
    pub saved: u64,
    pub marks: Vec<SavedBookmark>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Store {
    pub files: BTreeMap<String, Entry>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Path key: as given, lowercase on Windows (case-insensitive paths).
fn key(path: &Path) -> String {
    let s = path.to_string_lossy();
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s.into_owned()
    }
}

pub fn store_path() -> Option<PathBuf> {
    crate::settings::config_dir().map(|d| d.join("bookmarks.json"))
}

impl Store {
    pub fn load_from(path: &Path) -> Store {
        fs::read(path)
            .ok()
            .and_then(|b| {
                let b = b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b).to_vec();
                serde_json::from_slice(&b).ok()
            })
            .unwrap_or_default()
    }

    pub fn save_to(&self, path: &Path) {
        if let Some(d) = path.parent() {
            let _ = fs::create_dir_all(d);
        }
        if let Ok(json) = serde_json::to_vec(self) {
            let tmp = path.with_extension("json.tmp");
            let ok = myedit_core::replace_private(&tmp)
                .and_then(|mut f| std::io::Write::write_all(&mut f, &json))
                .is_ok();
            if ok {
                let _ = fs::rename(&tmp, path);
            }
        }
    }

    /// Drops entries older than `days` (0: drops everything).
    pub fn expire(&mut self, days: u32, now: u64) {
        let max_age = u64::from(days) * 86_400;
        self.files
            .retain(|_, e| days > 0 && now.saturating_sub(e.saved) <= max_age);
        if self.files.len() > MAX_FILES {
            let mut ages: Vec<(u64, String)> = self
                .files
                .iter()
                .map(|(k, e)| (e.saved, k.clone()))
                .collect();
            ages.sort();
            for (_, k) in ages.into_iter().take(self.files.len() - MAX_FILES) {
                self.files.remove(&k);
            }
        }
    }

    /// Remembers the bookmarks of `path` (none: forgets it).
    pub fn put(&mut self, path: &Path, fp: Fingerprint, mut marks: Vec<SavedBookmark>, now: u64) {
        let k = key(path);
        if marks.is_empty() {
            self.files.remove(&k);
            return;
        }
        marks.truncate(MAX_PER_FILE);
        self.files.insert(
            k,
            Entry {
                fp,
                saved: now,
                marks,
            },
        );
    }

    /// The bookmarks saved for `path` if it is still the same file (an
    /// entry for another file at that path is dropped).
    pub fn get(&mut self, path: &Path, fp: &Fingerprint) -> Option<Vec<SavedBookmark>> {
        let k = key(path);
        let e = self.files.get(&k)?;
        if e.fp.same_file(fp) {
            Some(e.marks.clone())
        } else {
            self.files.remove(&k);
            None
        }
    }
}

/// The on-disk store, loaded lazily and written when it changed.
#[derive(Default)]
pub struct Persisted {
    store: Option<Store>,
    dirty: bool,
}

impl Persisted {
    fn store(&mut self, days: u32) -> &mut Store {
        self.store.get_or_insert_with(|| {
            let mut s = store_path()
                .map(|p| Store::load_from(&p))
                .unwrap_or_default();
            s.expire(days, now_secs());
            s
        })
    }

    pub fn remember(&mut self, path: &Path, marks: Vec<SavedBookmark>, days: u32) {
        if days == 0 {
            return;
        }
        let Some(fp) = Fingerprint::of(path) else {
            return;
        };
        let had = self.store(days).files.contains_key(&key(path));
        if marks.is_empty() && !had {
            return;
        }
        self.store(days).put(path, fp, marks, now_secs());
        self.dirty = true;
    }

    pub fn recall(&mut self, path: &Path, days: u32) -> Option<Vec<SavedBookmark>> {
        if days == 0 {
            return None;
        }
        let fp = Fingerprint::of(path)?;
        let before = self.store(days).files.len();
        let r = self.store(days).get(path, &fp);
        self.dirty |= self.store(days).files.len() != before;
        r
    }

    /// Forgets every saved bookmark.
    pub fn clear(&mut self) {
        self.store = Some(Store::default());
        self.dirty = true;
        self.flush();
    }

    pub fn flush(&mut self) {
        if !std::mem::take(&mut self.dirty) {
            return;
        }
        if let (Some(s), Some(p)) = (&self.store, store_path()) {
            s.save_to(&p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bm(line: u64, a: &str) -> SavedBookmark {
        SavedBookmark {
            line,
            anchor: a.into(),
        }
    }

    #[test]
    fn entries_expire_and_are_bounded() {
        let mut s = Store::default();
        let fp = Fingerprint {
            len: 10,
            head: "aa".into(),
        };
        s.put(Path::new("/a"), fp.clone(), vec![bm(1, "x")], 1000);
        s.put(
            Path::new("/b"),
            fp.clone(),
            vec![bm(2, "y")],
            1000 + 5 * 86_400,
        );
        s.expire(3, 1000 + 5 * 86_400);
        assert_eq!(s.files.len(), 1);
        assert!(s.get(Path::new("/b"), &fp).is_some());
        // An empty list forgets the file.
        s.put(Path::new("/b"), fp.clone(), vec![], 0);
        assert!(s.files.is_empty());
        for i in 0..MAX_FILES + 5 {
            s.put(
                Path::new(&format!("/f{i}")),
                fp.clone(),
                vec![bm(0, "")],
                i as u64,
            );
        }
        s.expire(36500, MAX_FILES as u64 + 10);
        assert_eq!(s.files.len(), MAX_FILES);
        assert!(!s.files.contains_key(&key(Path::new("/f0"))));
        s.expire(0, 0);
        assert!(s.files.is_empty());
    }

    #[test]
    fn fingerprint_tells_files_apart() {
        let dir = std::env::temp_dir().join(format!("myedit-bmstore-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.txt");
        fs::write(&p, "uno\ndos\n").unwrap();
        let mut s = Store::default();
        let fp = Fingerprint::of(&p).unwrap();
        s.put(&p, fp, vec![bm(1, "dos")], 5);
        // Grown (log): same file.
        fs::write(&p, "uno\ndos\ntres\n").unwrap();
        let fp2 = Fingerprint::of(&p).unwrap();
        assert_eq!(s.get(&p, &fp2), Some(vec![bm(1, "dos")]));
        // Another file: dropped.
        fs::write(&p, "otro\n").unwrap();
        let fp3 = Fingerprint::of(&p).unwrap();
        assert_eq!(s.get(&p, &fp3), None);
        assert!(s.files.is_empty());
        // Round trip through JSON.
        s.put(&p, fp3, vec![bm(0, "otro")], 7);
        let out = dir.join("bookmarks.json");
        s.save_to(&out);
        assert_eq!(Store::load_from(&out), s);
        let _ = fs::remove_dir_all(&dir);
    }
}
