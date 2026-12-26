//! Storage of the user's API keys (one per provider) and of the MCP
//! server token.
//!
//! * Windows: encrypted with DPAPI (`CryptProtectData`, current user scope,
//!   no UI, an application-specific entropy) in `<dir>\ai_key.bin`. Only the
//!   same Windows user on the same machine can decrypt it.
//! * Linux: the Secret Service (GNOME Keyring, KWallet) through
//!   `secret-tool` when it is installed; otherwise plain text in
//!   `<dir>/ai_key*` created with mode 0600 (owner read/write only).
//!
//! The Anthropic key keeps its original file name (`ai_key.bin`); other
//! secrets are `ai_key_<name>.bin` (`ai_key_<name>` on Unix).
//!
//! `<dir>` is the app's config folder (`%APPDATA%\MyEdit`,
//! `$XDG_CONFIG_HOME/myedit`). The key is never written anywhere else and
//! never logged; errors never include it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// File name of the stored key inside the config folder.
#[cfg(windows)]
pub const KEY_FILE: &str = "ai_key.bin";
#[cfg(not(windows))]
pub const KEY_FILE: &str = "ai_key";

pub fn key_path(dir: &Path) -> PathBuf {
    dir.join(KEY_FILE)
}

/// Basic shape check of a key typed by the user.
pub fn validate_key(key: &str) -> Result<&str, &'static str> {
    let k = key.trim();
    if k.is_empty() {
        Err("La clave está vacía")
    } else if k.len() < 20 || k.len() > 512 {
        Err("La clave no parece una clave de API de Anthropic")
    } else if !k.bytes().all(|b| b.is_ascii_graphic()) {
        Err("La clave contiene espacios o caracteres no válidos")
    } else {
        Ok(k)
    }
}

/// Stores `key` (replacing any previous one).
pub fn save_key(dir: &Path, key: &str) -> io::Result<()> {
    let key = validate_key(key).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    fs::create_dir_all(dir)?;
    #[cfg(target_os = "linux")]
    if secret_service::store(ANTHROPIC, key) {
        let _ = fs::remove_file(key_path(dir));
        return fs::write(secret_service::marker(dir, ANTHROPIC), b"");
    }
    let data = protect(key.as_bytes())?;
    let path = key_path(dir);
    let tmp = path.with_extension("tmp");
    write_private(&tmp, &data)?;
    fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// The stored key, if there is one and it can be read.
pub fn load_key(dir: &Path) -> Option<String> {
    #[cfg(target_os = "linux")]
    if secret_service::marker(dir, ANTHROPIC).is_file() {
        return secret_service::lookup(ANTHROPIC);
    }
    let data = fs::read(key_path(dir)).ok()?;
    let plain = unprotect(&data).ok()?;
    let s = String::from_utf8(plain).ok()?;
    validate_key(&s).ok().map(str::to_string)
}

pub fn has_key(dir: &Path) -> bool {
    has_secret(dir, ANTHROPIC)
}

/// Deletes the stored key.
pub fn delete_key(dir: &Path) -> io::Result<()> {
    delete_secret(dir, ANTHROPIC)
}

/// Name of the Anthropic key (stored in [`KEY_FILE`]).
pub const ANTHROPIC: &str = "anthropic";

/// File of secret `name` inside `dir`.
pub fn secret_path(dir: &Path, name: &str) -> PathBuf {
    if name == ANTHROPIC {
        return key_path(dir);
    }
    let ext = if cfg!(windows) { ".bin" } else { "" };
    dir.join(format!("ai_key_{name}{ext}"))
}

/// Shape check of any secret (keys of other providers, tokens).
pub fn validate_secret(s: &str) -> Result<&str, &'static str> {
    let k = s.trim();
    if k.is_empty() {
        Err("La clave está vacía")
    } else if k.len() > 4096 {
        Err("La clave es demasiado larga")
    } else if !k.bytes().all(|b| b.is_ascii_graphic()) {
        Err("La clave contiene espacios o caracteres no válidos")
    } else {
        Ok(k)
    }
}

/// Stores secret `name` (the Anthropic key is checked as such).
pub fn save_secret(dir: &Path, name: &str, secret: &str) -> io::Result<()> {
    if name == ANTHROPIC {
        return save_key(dir, secret);
    }
    let s = validate_secret(secret).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    fs::create_dir_all(dir)?;
    #[cfg(target_os = "linux")]
    if secret_service::store(name, s) {
        let _ = fs::remove_file(secret_path(dir, name));
        return fs::write(secret_service::marker(dir, name), b"");
    }
    let data = protect(s.as_bytes())?;
    let path = secret_path(dir, name);
    let tmp = path.with_extension("tmp");
    write_private(&tmp, &data)?;
    fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

pub fn load_secret(dir: &Path, name: &str) -> Option<String> {
    if name == ANTHROPIC {
        return load_key(dir);
    }
    #[cfg(target_os = "linux")]
    if secret_service::marker(dir, name).is_file() {
        return secret_service::lookup(name);
    }
    let data = fs::read(secret_path(dir, name)).ok()?;
    let plain = unprotect(&data).ok()?;
    let s = String::from_utf8(plain).ok()?;
    validate_secret(&s).ok().map(str::to_string)
}

pub fn has_secret(dir: &Path, name: &str) -> bool {
    #[cfg(target_os = "linux")]
    if secret_service::marker(dir, name).is_file() {
        return true;
    }
    secret_path(dir, name).is_file()
}

pub fn delete_secret(dir: &Path, name: &str) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let m = secret_service::marker(dir, name);
        if m.is_file() {
            secret_service::clear(name);
            let _ = fs::remove_file(m);
        }
    }
    match fs::remove_file(secret_path(dir, name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// The Secret Service through `secret-tool` (libsecret). The secret goes
/// through the child's stdin, never its command line.
#[cfg(target_os = "linux")]
mod secret_service {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    pub fn marker(dir: &Path, name: &str) -> PathBuf {
        dir.join(format!("ai_key_{name}.secret-service"))
    }

    pub fn store(name: &str, secret: &str) -> bool {
        // Tests (and MYEDIT_NO_SECRET_SERVICE=1) never touch the keyring.
        if cfg!(test) || std::env::var_os("MYEDIT_NO_SECRET_SERVICE").is_some() {
            return false;
        }
        let child = Command::new("secret-tool")
            .args([
                "store",
                "--label",
                &format!("My Edit: {name}"),
                "application",
                "myedit",
                "secret",
                name,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else { return false };
        if let Some(mut i) = child.stdin.take() {
            if i.write_all(secret.as_bytes()).is_err() {
                return false;
            }
        }
        child.wait().is_ok_and(|s| s.success())
    }

    pub fn lookup(name: &str) -> Option<String> {
        let out = Command::new("secret-tool")
            .args(["lookup", "application", "myedit", "secret", name])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let s = String::from_utf8(out.stdout).ok()?;
        let s = s.trim();
        (out.status.success() && !s.is_empty()).then(|| s.to_string())
    }

    pub fn clear(name: &str) {
        let _ = Command::new("secret-tool")
            .args(["clear", "application", "myedit", "secret", name])
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let _ = fs::remove_file(path);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    // The umask can only remove bits; make sure it is exactly 0600.
    f.set_permissions(fs::Permissions::from_mode(0o600))?;
    f.write_all(data)?;
    f.sync_all()
}

#[cfg(not(unix))]
fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    // Windows: the file is DPAPI-encrypted and lives in the user's own
    // profile folder (only that user and administrators can read it).
    fs::write(path, data)
}

#[cfg(windows)]
mod dpapi {
    use std::io;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    /// Extra secret mixed into the encryption: another program of the same
    /// user calling DPAPI without it cannot decrypt the blob by accident.
    const ENTROPY: &[u8] = b"MyEdit/ai-key/v1";

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        }
    }

    fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        // SAFETY: DPAPI returned `cbData` bytes at `pbData`, allocated with
        // LocalAlloc; they are copied and then freed exactly once.
        unsafe {
            let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            LocalFree(out.pbData as _);
            v
        }
    }

    pub fn protect(data: &[u8]) -> io::Result<Vec<u8>> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: input/entropy point to live buffers for the duration of
        // the call; `out` receives a LocalAlloc'd buffer released in take().
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                &entropy,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(take(out))
    }

    pub fn unprotect(data: &[u8]) -> io::Result<Vec<u8>> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: as in protect().
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                &entropy,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(take(out))
    }
}

#[cfg(windows)]
use dpapi::{protect, unprotect};

#[cfg(not(windows))]
fn protect(data: &[u8]) -> io::Result<Vec<u8>> {
    Ok(data.to_vec())
}

#[cfg(not(windows))]
fn unprotect(data: &[u8]) -> io::Result<Vec<u8>> {
    Ok(data.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAKE: &str = "sk-ant-test-0123456789abcdefghijklmnop";

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("myedit-ai-key-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn round_trip_and_not_plain_text_on_windows() {
        let d = tmp("rt");
        assert!(load_key(&d).is_none());
        save_key(&d, &format!("  {FAKE}\n")).unwrap();
        assert!(has_key(&d));
        assert_eq!(load_key(&d).as_deref(), Some(FAKE));
        let raw = fs::read(key_path(&d)).unwrap();
        let contains = raw.windows(FAKE.len()).any(|w| w == FAKE.as_bytes());
        if cfg!(windows) {
            assert!(!contains, "DPAPI blob must not contain the key");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(key_path(&d)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        delete_key(&d).unwrap();
        assert!(!has_key(&d));
        delete_key(&d).unwrap();
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn invalid_keys_are_rejected() {
        let d = tmp("bad");
        assert!(save_key(&d, "").is_err());
        assert!(save_key(&d, "short").is_err());
        assert!(save_key(&d, "sk-ant with spaces inside the key value").is_err());
        assert!(!has_key(&d));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn named_secrets_are_separate() {
        let d = tmp("named");
        save_secret(&d, "openai", "sk-proj-abc").unwrap();
        save_secret(&d, ANTHROPIC, FAKE).unwrap();
        assert!(has_secret(&d, "openai") && has_key(&d));
        assert_eq!(load_secret(&d, "openai").as_deref(), Some("sk-proj-abc"));
        assert_eq!(load_secret(&d, ANTHROPIC).as_deref(), Some(FAKE));
        assert!(save_secret(&d, "openai", "con espacio").is_err());
        if cfg!(windows) {
            let raw = fs::read(secret_path(&d, "openai")).unwrap();
            assert!(!raw.windows(11).any(|w| w == b"sk-proj-abc"));
        }
        delete_secret(&d, "openai").unwrap();
        assert!(!has_secret(&d, "openai") && has_key(&d));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn corrupt_file_reads_as_no_key() {
        let d = tmp("corrupt");
        fs::create_dir_all(&d).unwrap();
        fs::write(key_path(&d), b"\x00\x01garbage").unwrap();
        assert!(load_key(&d).is_none());
        let _ = fs::remove_dir_all(&d);
    }
}
