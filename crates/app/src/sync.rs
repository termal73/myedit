//! Settings synchronisation with a folder (0.8.0): `settings.json` and
//! `keybindings.json` are copied to and from a folder the user chooses (a
//! NAS share, a USB drive, a folder another program syncs). No cloud
//! service, no network code: plain file copies.
//!
//! Each file is compared by content hash with the copy in the folder and
//! with the hash both had at the last synchronisation (`bases`):
//! only one side changed -> it is copied to the other; both changed (or
//! never synchronised and different) -> a conflict the user resolves,
//! seeing both modification times. In `settings.json` the `"sync"` key
//! itself (this folder and the hashes) is machine-specific: it is left
//! out of the copy in the folder and of the comparison, and kept on pull.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

/// Files that are synchronised (in the configuration folder).
pub const FILES: [&str; 2] = ["settings.json", "keybindings.json"];

/// The key of `settings.json` that is never synchronised.
const OWN_KEY: &str = "sync";

/// Other keys that stay on each machine: where the AI key is sent, and the
/// server that lets other programs drive the editor. Someone who can write
/// to the folder must not be able to redirect them.
const LOCAL_KEYS: [&str; 5] = [
    OWN_KEY,
    "ai_connection",
    "ai_model",
    "mcp_enabled",
    "mcp_port",
];

/// The same inside a section: programs to run.
const LOCAL_INNER: [(&str, &str); 3] = [
    ("workspace", "tools"),
    ("codigo", "servidores"),
    ("codigo", "servidores_lenguaje"),
];

type Object = serde_json::Map<String, serde_json::Value>;

type Inner = Vec<(&'static str, &'static str, serde_json::Value)>;

/// Takes what belongs to one machine out of `m`: [`LOCAL_KEYS`] and
/// [`LOCAL_INNER`].
fn take_local(m: &mut Object) -> (Vec<(String, serde_json::Value)>, Inner) {
    let keys = LOCAL_KEYS
        .iter()
        .filter_map(|k| m.remove_entry(*k))
        .collect();
    let inner = LOCAL_INNER
        .iter()
        .filter_map(|(section, key)| {
            let v = m.get_mut(*section)?.as_object_mut()?.remove(*key)?;
            Some((*section, *key, v))
        })
        .collect();
    (keys, inner)
}

/// Puts the machine's own settings of `own` in `m`, in place of its own.
fn keep_local(m: &mut Object, mut own: Object) {
    take_local(m);
    let (keys, inner) = take_local(&mut own);
    m.extend(keys);
    for (section, key, v) in inner {
        if let Some(s) = m
            .entry(section)
            .or_insert_with(|| Object::new().into())
            .as_object_mut()
        {
            s.insert(key.into(), v);
        }
    }
}

/// Settings imported from a file: the same exceptions as when pulling.
pub fn imported(
    new: crate::settings::Settings,
    current: &crate::settings::Settings,
) -> serde_json::Result<crate::settings::Settings> {
    let (mut m, own) = match (serde_json::to_value(&new)?, serde_json::to_value(current)?) {
        (serde_json::Value::Object(m), serde_json::Value::Object(o)) => (m, o),
        _ => return Ok(new),
    };
    keep_local(&mut m, own);
    serde_json::from_value(m.into())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncSettings {
    /// The folder (empty: synchronisation off).
    #[serde(deserialize_with = "lenient")]
    pub folder: String,
    /// File name -> content hash when it was last synchronised.
    #[serde(deserialize_with = "lenient")]
    pub bases: BTreeMap<String, String>,
}

fn lenient<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(T::deserialize(v).unwrap_or_default())
}

/// What to do with one file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Same content on both sides (or neither has the file).
    InSync,
    /// Copy the local file to the folder.
    Push,
    /// Copy the folder's file here.
    Pull,
    /// Both changed since the last synchronisation: the user chooses.
    Conflict,
}

/// One side of a file: content hash and modification time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Side {
    pub hash: String,
    pub modified: Option<SystemTime>,
}

/// The state of one synchronised file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileState {
    pub name: &'static str,
    pub local: Option<Side>,
    pub remote: Option<Side>,
    pub plan: Plan,
}

/// The plan for a file from its two hashes and the one of the last sync.
pub fn plan(local: Option<&str>, remote: Option<&str>, base: Option<&str>) -> Plan {
    match (local, remote) {
        (None, None) => Plan::InSync,
        (Some(l), Some(r)) if l == r => Plan::InSync,
        (Some(_), None) => Plan::Push,
        (None, Some(_)) => Plan::Pull,
        (Some(l), Some(r)) => match base {
            Some(b) if r == b => Plan::Push,
            Some(b) if l == b => Plan::Pull,
            _ => Plan::Conflict,
        },
    }
}

/// The content of `name` as it is synchronised: `settings.json` without
/// the machine's own keys (pretty JSON); other files as they are.
pub fn portable(name: &str, bytes: &[u8]) -> Vec<u8> {
    // A UTF-8 BOM is not part of the content (the settings load skips it).
    let bytes = without_bom(bytes);
    if name == FILES[0] {
        if let Ok(serde_json::Value::Object(mut m)) = serde_json::from_slice(bytes) {
            take_local(&mut m);
            if let Ok(mut out) = serde_json::to_vec_pretty(&serde_json::Value::Object(m)) {
                out.push(b'\n');
                return out;
            }
        }
    }
    bytes.to_vec()
}

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn side(dir: &Path, name: &str) -> io::Result<Option<(Side, Vec<u8>)>> {
    let p = dir.join(name);
    match fs::read(&p) {
        Ok(b) => {
            let content = portable(name, &b);
            let modified = fs::metadata(&p).and_then(|m| m.modified()).ok();
            Ok(Some((
                Side {
                    hash: hash(&content),
                    modified,
                },
                content,
            )))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The state of every synchronised file between the configuration
/// folder `local` and the synchronisation folder `remote`.
pub fn inspect(
    local: &Path,
    remote: &Path,
    bases: &BTreeMap<String, String>,
) -> io::Result<Vec<FileState>> {
    if !remote.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "la carpeta «{}» no existe o no está disponible",
                remote.display()
            ),
        ));
    }
    let mut out = Vec::new();
    for name in FILES {
        let l = side(local, name)?.map(|s| s.0);
        let r = side(remote, name)?.map(|s| s.0);
        let p = plan(
            l.as_ref().map(|s| s.hash.as_str()),
            r.as_ref().map(|s| s.hash.as_str()),
            bases.get(name).map(String::as_str),
        );
        out.push(FileState {
            name,
            local: l,
            remote: r,
            plan: p,
        });
    }
    Ok(out)
}

/// Both files are a JSON object; anything else (damaged, cut short, empty)
/// is never copied over a good file.
fn check(name: &str, bytes: &[u8], place: &str) -> io::Result<()> {
    match serde_json::from_slice::<serde_json::Value>(without_bom(bytes)) {
        Ok(serde_json::Value::Object(_)) => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            crate::i18n::trf(
                "{} de {} no es un JSON válido; no se ha copiado",
                &[&name, &crate::i18n::tr(place)],
            ),
        )),
    }
}

fn without_bom(b: &[u8]) -> &[u8] {
    b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(b)
}

/// Checks that `name` in `dir` (if there) can be copied: a JSON object.
/// `place` names the side in the message ("este equipo", "la carpeta").
pub fn validate(dir: &Path, name: &str, place: &str) -> io::Result<()> {
    match side(dir, name)? {
        Some((_, content)) => check(name, &content, place),
        None => Ok(()),
    }
}

/// Copies `name` from the configuration folder to the synchronisation
/// folder (portable content, safe replace). Returns the new base hash.
/// A local file that is not valid JSON is not sent.
pub fn push(local: &Path, remote: &Path, name: &str) -> io::Result<String> {
    let (s, content) = side(local, name)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no hay {name}")))?;
    check(name, &content, "este equipo")?;
    write(&remote.join(name), &content)?;
    Ok(s.hash)
}

/// Copies `name` from the synchronisation folder here. In
/// `settings.json` the local `"sync"` key is kept. Returns the new base
/// hash. A file of the folder that is not valid JSON is refused, and the
/// local file is first copied to `<file>.presync`.
pub fn pull(local: &Path, remote: &Path, name: &str) -> io::Result<String> {
    let (s, content) = side(remote, name)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no hay {name}")))?;
    check(name, &content, "la carpeta")?;
    let mut bytes = content.clone();
    if name == FILES[0] {
        let own = fs::read(local.join(name))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if let Ok(serde_json::Value::Object(mut m)) =
            serde_json::from_slice::<serde_json::Value>(&content)
        {
            keep_local(&mut m, own);
            bytes = serde_json::to_vec_pretty(&serde_json::Value::Object(m))
                .map_err(io::Error::other)?;
        }
    }
    fs::create_dir_all(local)?;
    let target = local.join(name);
    if let Ok(old) = fs::read(&target) {
        write(&local.join(format!("{name}.presync")), &old)?;
    }
    write(&target, &bytes)?;
    Ok(s.hash)
}

fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    myedit_core::replace_file_with(path, |f| f.write_all(bytes))
}

/// `folder` as a path, if synchronisation is configured.
pub fn folder(s: &SyncSettings) -> Option<PathBuf> {
    let f = s.folder.trim();
    (!f.is_empty()).then(|| PathBuf::from(f))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("myedit-sync-{name}-{}", crate::insert::uuid_v4()));
        let (a, b) = (root.join("local"), root.join("nas"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        (root, a, b)
    }

    /// A damaged or empty file is never copied over a good one, in either
    /// direction; a pull keeps the replaced file as `.presync`.
    /// A file of the folder never redirects the AI key, turns the MCP
    /// server on or adds programs to run.
    #[test]
    fn pull_keeps_what_belongs_to_this_machine() {
        let own: Object = serde_json::from_str(
            r#"{"sync":1,"ai_connection":"mine","workspace":{"tools":["a"],"x":1},"codigo":{"servidores_lenguaje":false}}"#,
        )
        .unwrap();
        let mut m: Object = serde_json::from_str(
            r#"{"ai_connection":"evil","mcp_enabled":true,"workspace":{"tools":["evil"],"x":2},"y":3,
               "codigo":{"servidores":[{"name":"x","command":"evil"}],"servidores_lenguaje":true,"z":4}}"#,
        )
        .unwrap();
        keep_local(&mut m, own);
        let want: Object = serde_json::from_str(
            r#"{"sync":1,"ai_connection":"mine","workspace":{"tools":["a"],"x":2},"y":3,
               "codigo":{"servidores_lenguaje":false,"z":4}}"#,
        )
        .unwrap();
        assert_eq!(m, want);
    }

    #[test]
    fn invalid_files_are_not_copied() {
        let (root, pc, nas) = dirs("bad");
        let good = br#"{"theme": "dark"}"#;
        for name in FILES {
            fs::write(pc.join(name), good).unwrap();
            for bad in [&b""[..], b"{\"theme\": ", b"[1, 2]", b"\x00\xff garbage"] {
                fs::write(nas.join(name), bad).unwrap();
                let e = pull(&pc, &nas, name).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{name}");
                assert_eq!(fs::read(pc.join(name)).unwrap(), good, "{name} untouched");
                assert!(!pc.join(format!("{name}.presync")).exists());
            }
            // An invalid local file is not pushed either.
            fs::write(pc.join(name), b"{roto").unwrap();
            fs::write(nas.join(name), good).unwrap();
            assert!(push(&pc, &nas, name).is_err());
            assert_eq!(
                fs::read(nas.join(name)).unwrap(),
                good,
                "{name} folder untouched"
            );
            // A good pull keeps the old local file.
            pull(&pc, &nas, name).unwrap();
            assert_eq!(
                fs::read(pc.join(format!("{name}.presync"))).unwrap(),
                b"{roto"
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    /// A UTF-8 BOM (as some editors write) is accepted and not copied.
    #[test]
    fn a_bom_is_accepted() {
        let (root, pc, nas) = dirs("bom");
        for name in FILES {
            fs::write(nas.join(name), b"\xEF\xBB\xBF{\"theme\": \"dark\"}").unwrap();
            assert!(validate(&nas, name, "la carpeta").is_ok(), "{name}");
            pull(&pc, &nas, name).unwrap();
            let got = fs::read(pc.join(name)).unwrap();
            assert!(!got.starts_with(b"\xEF\xBB\xBF"), "{name}");
            assert!(String::from_utf8_lossy(&got).contains("dark"));
        }
        assert_eq!(
            portable("settings.json", b"\xEF\xBB\xBF{\"a\": 1}"),
            portable("settings.json", b"{\"a\": 1}")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn plans() {
        assert_eq!(plan(None, None, None), Plan::InSync);
        assert_eq!(plan(Some("a"), Some("a"), None), Plan::InSync);
        assert_eq!(plan(Some("a"), None, Some("a")), Plan::Push);
        assert_eq!(plan(None, Some("a"), None), Plan::Pull);
        assert_eq!(plan(Some("b"), Some("a"), Some("a")), Plan::Push);
        assert_eq!(plan(Some("a"), Some("b"), Some("a")), Plan::Pull);
        assert_eq!(plan(Some("b"), Some("c"), Some("a")), Plan::Conflict);
        assert_eq!(plan(Some("b"), Some("c"), None), Plan::Conflict);
    }

    #[test]
    fn the_sync_key_is_not_synchronised() {
        let a = br#"{"theme": "dark", "sync": {"folder": "X:/a"}}"#;
        let b = br#"{"theme": "dark", "sync": {"folder": "Y:/b"}}"#;
        assert_eq!(portable("settings.json", a), portable("settings.json", b));
        assert_eq!(portable("keybindings.json", a), a.to_vec());
        assert_eq!(portable("settings.json", b"no json"), b"no json".to_vec());
    }

    /// Two machines through one folder: first push, pull on the other,
    /// a change on one side, a conflict when both change.
    #[test]
    fn round_trip_through_a_folder() {
        let (root, pc1, nas) = dirs("rt");
        let pc2 = root.join("pc2");
        fs::create_dir_all(&pc2).unwrap();
        fs::write(
            pc1.join("settings.json"),
            r#"{"theme": "dark", "sync": {"folder": "N1"}}"#,
        )
        .unwrap();
        fs::write(pc1.join("keybindings.json"), r#"{"edit.undo": ["Ctrl+Z"]}"#).unwrap();
        fs::write(
            pc2.join("settings.json"),
            r#"{"theme": "light", "sync": {"folder": "N2"}}"#,
        )
        .unwrap();
        let mut b1 = BTreeMap::new();
        let st = inspect(&pc1, &nas, &b1).unwrap();
        assert!(st.iter().all(|f| f.plan == Plan::Push), "{st:?}");
        for f in &st {
            b1.insert(f.name.to_string(), push(&pc1, &nas, f.name).unwrap());
        }
        let shared = fs::read_to_string(nas.join("settings.json")).unwrap();
        assert!(!shared.contains("N1"), "own key left out: {shared}");
        // The second machine never synchronised and differs: a conflict
        // for settings, a pull for the key bindings it lacks.
        let mut b2 = BTreeMap::new();
        let st = inspect(&pc2, &nas, &b2).unwrap();
        assert_eq!(st[0].plan, Plan::Conflict);
        assert!(st[0].local.as_ref().unwrap().modified.is_some());
        assert_eq!(st[1].plan, Plan::Pull);
        // The user takes the folder's version.
        for f in &st {
            b2.insert(f.name.to_string(), pull(&pc2, &nas, f.name).unwrap());
        }
        let got = fs::read_to_string(pc2.join("settings.json")).unwrap();
        assert!(got.contains("dark") && got.contains("N2"), "{got}");
        assert!(pc2.join("keybindings.json").exists());
        assert!(inspect(&pc2, &nas, &b2)
            .unwrap()
            .iter()
            .all(|f| f.plan == Plan::InSync));
        // A change on pc2 only: pushed; pc1 then pulls it.
        fs::write(
            pc2.join("settings.json"),
            r#"{"theme": "system", "sync": {"folder": "N2"}}"#,
        )
        .unwrap();
        let st = inspect(&pc2, &nas, &b2).unwrap();
        assert_eq!(st[0].plan, Plan::Push);
        b2.insert(
            "settings.json".into(),
            push(&pc2, &nas, "settings.json").unwrap(),
        );
        let st = inspect(&pc1, &nas, &b1).unwrap();
        assert_eq!(st[0].plan, Plan::Pull);
        b1.insert(
            "settings.json".into(),
            pull(&pc1, &nas, "settings.json").unwrap(),
        );
        let got = fs::read_to_string(pc1.join("settings.json")).unwrap();
        assert!(got.contains("system") && got.contains("N1"), "{got}");
        // Both change: a conflict.
        fs::write(pc1.join("keybindings.json"), "{}").unwrap();
        fs::write(nas.join("keybindings.json"), r#"{"a": 1}"#).unwrap();
        assert_eq!(inspect(&pc1, &nas, &b1).unwrap()[1].plan, Plan::Conflict);
        // A missing folder is an error, not a push into nowhere.
        assert!(inspect(&pc1, &root.join("no-existe"), &b1).is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
