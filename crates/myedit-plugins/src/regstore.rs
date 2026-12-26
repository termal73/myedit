//! Emulation of `EE_REG_SET_VALUE` / `EE_REG_QUERY_VALUE`: plug-ins keep
//! their settings through the host, which here is a JSON file
//! (`%APPDATA%\MyEdit\plugins\settings.json`) instead of EmEditor's
//! registry keys, which are never written.
//!
//! Layout: `{ "<dwKey hex>": { "<pszConfig>": { "<value>": { "type": n,
//! "data": "<hex>" } } } }`. Semantics follow `RegQueryValueEx`:
//! `ERROR_MORE_DATA` with the required size, `ERROR_FILE_NOT_FOUND`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const ERROR_SUCCESS: i32 = 0;
pub const ERROR_FILE_NOT_FOUND: i32 = 2;
pub const ERROR_MORE_DATA: i32 = 234;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegValue {
    #[serde(rename = "type")]
    pub ty: u32,
    #[serde(with = "hex_bytes")]
    pub data: Vec<u8>,
}

type Values = BTreeMap<String, RegValue>;
type Configs = BTreeMap<String, Values>;

/// Outcome of a query.
#[derive(Debug, PartialEq, Eq)]
pub enum Query<'a> {
    Found(&'a RegValue),
    NotFound,
}

#[derive(Debug, Default)]
pub struct RegStore {
    path: Option<PathBuf>,
    keys: BTreeMap<String, Configs>,
}

fn key_name(key: u32) -> String {
    format!("{key:08x}")
}

impl RegStore {
    /// An in-memory store (tests).
    pub fn memory() -> RegStore {
        RegStore::default()
    }

    /// Loads `path` (missing or unreadable files start empty).
    pub fn open(path: PathBuf) -> RegStore {
        let keys = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        RegStore {
            path: Some(path),
            keys,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn get(&self, key: u32, config: &str, value: &str) -> Query<'_> {
        match self
            .keys
            .get(&key_name(key))
            .and_then(|c| c.get(&config.to_ascii_lowercase()))
            .and_then(|v| v.get(&value.to_ascii_lowercase()))
        {
            Some(v) => Query::Found(v),
            None => Query::NotFound,
        }
    }

    /// Sets a value; `value == None` deletes the whole config (the SDK's
    /// `EraseProfile`), `data == None` deletes one value (`EraseEntry`).
    pub fn set(
        &mut self,
        key: u32,
        config: &str,
        value: Option<&str>,
        ty: u32,
        data: Option<&[u8]>,
    ) {
        let configs = self.keys.entry(key_name(key)).or_default();
        let config = config.to_ascii_lowercase();
        match (value, data) {
            (None, _) => {
                configs.remove(&config);
            }
            (Some(v), None) => {
                if let Some(vals) = configs.get_mut(&config) {
                    vals.remove(&v.to_ascii_lowercase());
                }
            }
            (Some(v), Some(d)) => {
                configs.entry(config).or_default().insert(
                    v.to_ascii_lowercase(),
                    RegValue {
                        ty,
                        data: d.to_vec(),
                    },
                );
            }
        }
        if let Err(e) = self.save() {
            eprintln!("myedit-plugins: no se pudo guardar la configuración de plug-ins: {e}");
        }
    }

    /// Forgets every setting of one plug-in config name (uninstall).
    pub fn forget(&mut self, config: &str) {
        let config = config.to_ascii_lowercase();
        for c in self.keys.values_mut() {
            c.remove(&config);
        }
        let _ = self.save();
    }

    fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_vec_pretty(&self.keys).map_err(io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, path)
    }
}

/// `RegQueryValueEx` buffer semantics: given the stored data and the
/// caller's buffer capacity, returns `(status, bytes to copy, size to
/// report)`. `cap == None` is a size query (NULL data pointer).
pub fn query_result(
    data_len: usize,
    cap: Option<usize>,
    variable_size: bool,
) -> (i32, usize, usize) {
    match cap {
        None => (ERROR_SUCCESS, 0, data_len),
        Some(c) if c < data_len => {
            let _ = variable_size;
            (ERROR_MORE_DATA, 0, data_len)
        }
        Some(_) => (ERROR_SUCCESS, data_len, data_len),
    }
}

mod hex_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        let mut out = String::with_capacity(v.len() * 2);
        for b in v {
            out.push_str(&format!("{b:02x}"));
        }
        s.serialize_str(&out)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16))
            .collect::<Result<_, _>>()
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_query_and_delete() {
        let mut s = RegStore::memory();
        s.set(
            0x7fffff30,
            "WordCount",
            Some("Flags"),
            4,
            Some(&7u32.to_le_bytes()),
        );
        match s.get(0x7fffff30, "wordcount", "flags") {
            Query::Found(v) => assert_eq!(v.data, 7u32.to_le_bytes()),
            Query::NotFound => panic!("missing"),
        }
        s.set(0x7fffff30, "WordCount", Some("Flags"), 4, None);
        assert_eq!(s.get(0x7fffff30, "WordCount", "Flags"), Query::NotFound);
        s.set(0x7fffff30, "WordCount", Some("A"), 1, Some(b"x\0"));
        s.set(0x7fffff30, "WordCount", None, 1, None);
        assert_eq!(s.get(0x7fffff30, "WordCount", "A"), Query::NotFound);
    }

    #[test]
    fn query_buffer_semantics() {
        assert_eq!(query_result(8, None, false), (ERROR_SUCCESS, 0, 8));
        assert_eq!(query_result(8, Some(4), false), (ERROR_MORE_DATA, 0, 8));
        assert_eq!(query_result(8, Some(16), false), (ERROR_SUCCESS, 8, 8));
    }

    #[test]
    fn persists_as_json() {
        let dir = std::env::temp_dir().join(format!("myedit-regstore-{}", std::process::id()));
        let path = dir.join("settings.json");
        let mut s = RegStore::open(path.clone());
        s.set(1, "P", Some("v"), 3, Some(&[1, 2, 255]));
        let s2 = RegStore::open(path);
        match s2.get(1, "p", "V") {
            Query::Found(v) => assert_eq!(v.data, vec![1, 2, 255]),
            Query::NotFound => panic!("not persisted"),
        }
        let _ = fs::remove_dir_all(dir);
    }
}
