//! Optional self-update for "My Edit": the Windows exe, and on Linux the
//! AppImage (only when running as one, i.e. `$APPIMAGE` is set; otherwise
//! [`can_self_update`] is false and the app just points to the download).
//!
//! All functions are blocking: call them from a background thread.
//! Updates are never mandatory: network problems and HTTP
//! errors such as 403 or 404 (nothing published) make [`check`] return `Ok(None)`.
//!
//! Manifest (`latest.json`, an asset of each GitHub release): the top level
//! describes the Windows exe (`platform`, `exe`, `sig`); an optional `linux`
//! object `{version, url, size, sha256, sig}` describes the AppImage. Each
//! build reads only its own part, so older Windows builds ignore `linux`.
//!
//! Signature contract: ed25519 (same key for both) over the UTF-8 string
//! `"{version}:{sha256hex}"` of the Windows exe (unchanged, so existing
//! Windows builds keep verifying), and `"linux-x64:{version}:{sha256hex}"`
//! of the AppImage: a signature is bound to its platform, so a Windows
//! `version`/`sha256`/`sig` triple copied into `linux` does not verify.
//!
//! Each build parses only its own part of the manifest (the rest stays an
//! untyped JSON value), so a malformed object for the other platform never
//! breaks the check.

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// Endpoint returning the latest published version.
///
/// Debug builds only: `MYEDIT_UPDATE_URL` and `MYEDIT_UPDATE_PUBKEY` (hex)
/// override the URL and the public key, so the updater can be tested against
/// a local server. Release builds ignore both.
pub const VERSION_URL: &str =
    "https://github.com/termal73/myedit/releases/latest/download/latest.json";
/// Ed25519 public key (hex) used to verify releases.
pub const PUBLIC_KEY: &str = "1544afd0b7e7d4f24a73bc0103a84e3263c700c71d56c39b5317730b231c9164";
/// Platform string this build accepts.
#[cfg(not(target_os = "linux"))]
pub const PLATFORM: &str = "windows-x64";
/// Platform string this build accepts.
#[cfg(target_os = "linux")]
pub const PLATFORM: &str = "linux-x64";

/// Extension of downloaded updates.
#[cfg(not(target_os = "linux"))]
const DOWNLOAD_EXT: &str = ".exe";
#[cfg(target_os = "linux")]
const DOWNLOAD_EXT: &str = ".AppImage";

#[cfg(unix)]
mod appimage;

/// Which part of the manifest a build reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    /// Top-level `platform` + `exe` + `sig`.
    Windows,
    /// The `linux` object.
    Linux,
}

const TARGET: Target = if cfg!(target_os = "linux") {
    Target::Linux
} else {
    Target::Windows
};

/// A verified, newer release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub notes: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

/// Outcome of [`check_status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckStatus {
    /// A newer, verified release exists.
    Available(UpdateInfo),
    /// The server answered and there is nothing newer (or nothing for this platform).
    UpToDate,
    /// Timeout, network error or HTTP error (403/404/5xx): no answer to trust.
    Unreachable,
}

#[derive(Debug)]
pub enum UpdateError {
    /// Malformed response or invalid version string.
    Invalid(String),
    /// Signature missing or does not verify.
    BadSignature,
    /// Downloaded file size or sha256 differs from the announced one.
    Integrity(String),
    /// Download cancelled through the cancel flag.
    Cancelled,
    Network(String),
    Io(io::Error),
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(s) => write!(f, "invalid update data: {s}"),
            Self::BadSignature => write!(f, "update signature verification failed"),
            Self::Integrity(s) => write!(f, "integrity check failed: {s}"),
            Self::Cancelled => write!(f, "download cancelled"),
            Self::Network(s) => write!(f, "network error: {s}"),
            Self::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl std::error::Error for UpdateError {}

impl From<io::Error> for UpdateError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, UpdateError>;

#[derive(Deserialize)]
struct Artifact {
    url: String,
    size: u64,
    sha256: String,
}

/// The `linux` object of the manifest: a self-contained, separately
/// versioned and signed release of the AppImage.
#[derive(Deserialize)]
struct LinuxRelease {
    version: String,
    url: String,
    size: u64,
    sha256: String,
    sig: String,
    /// Falls back to the top-level `notes`.
    notes: Option<String>,
}

/// The Windows part of the manifest (its top level). `exe` and `linux` are
/// kept as untyped values: only the part of the running platform is parsed.
#[derive(Deserialize)]
struct WindowsRelease {
    version: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    platform: String,
    #[serde(default)]
    exe: Option<serde_json::Value>,
    #[serde(default)]
    sig: String,
}

/// Message signed for a release of `target`.
fn signed_message(target: Target, version: &str, sha256: &str) -> String {
    match target {
        Target::Windows => format!("{version}:{sha256}"),
        Target::Linux => format!("linux-x64:{version}:{sha256}"),
    }
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(timeout).build()
}

fn parse_key(hex_key: &str) -> Option<VerifyingKey> {
    let bytes: [u8; 32] = hex::decode(hex_key).ok()?.try_into().ok()?;
    VerifyingKey::from_bytes(&bytes).ok()
}

fn verifying_key() -> VerifyingKey {
    #[cfg(debug_assertions)]
    if let Some(k) = std::env::var("MYEDIT_UPDATE_PUBKEY")
        .ok()
        .and_then(|k| parse_key(&k))
    {
        return k;
    }
    parse_key(PUBLIC_KEY).expect("PUBLIC_KEY is a valid ed25519 key")
}

fn version_url() -> String {
    #[cfg(debug_assertions)]
    if let Ok(u) = std::env::var("MYEDIT_UPDATE_URL") {
        return u;
    }
    VERSION_URL.to_string()
}

fn verify_sig(
    key: &VerifyingKey,
    target: Target,
    version: &str,
    sha256: &str,
    sig_hex: &str,
) -> bool {
    let Ok(raw) = hex::decode(sig_hex) else {
        return false;
    };
    let Ok(sig) = Signature::from_slice(&raw) else {
        return false;
    };
    key.verify(signed_message(target, version, sha256).as_bytes(), &sig)
        .is_ok()
}

/// Check the live server for an update newer than `current` (e.g. "0.1.0").
///
/// Returns `Ok(None)` when no update is available or when the server cannot
/// be reached (403, 404, timeout, network error). Errors only for a response
/// that was received but is malformed or badly signed.
pub fn check(current: &str) -> Result<Option<UpdateInfo>> {
    Ok(match check_status(current)? {
        CheckStatus::Available(i) => Some(i),
        CheckStatus::UpToDate | CheckStatus::Unreachable => None,
    })
}

/// Like [`check`] but tells "no update" apart from "server unreachable".
pub fn check_status(current: &str) -> Result<CheckStatus> {
    check_status_at(&version_url(), current, &verifying_key())
}

#[cfg(test)]
fn check_at(url: &str, current: &str, key: &VerifyingKey) -> Result<Option<UpdateInfo>> {
    Ok(match check_status_at(url, current, key)? {
        CheckStatus::Available(i) => Some(i),
        CheckStatus::UpToDate | CheckStatus::Unreachable => None,
    })
}

fn check_status_at(url: &str, current: &str, key: &VerifyingKey) -> Result<CheckStatus> {
    let cur = semver::Version::parse(current).map_err(|e| UpdateError::Invalid(e.to_string()))?;
    let resp = match agent(Duration::from_secs(8)).get(url).call() {
        Ok(r) => r,
        Err(_) => return Ok(CheckStatus::Unreachable), // 403/404/5xx/transport
    };
    let mut body = String::new();
    if resp
        .into_reader()
        .take(1 << 20)
        .read_to_string(&mut body)
        .is_err()
    {
        return Ok(CheckStatus::Unreachable);
    }
    Ok(match parse_remote(&body, &cur, key)? {
        Some(i) => CheckStatus::Available(i),
        None => CheckStatus::UpToDate,
    })
}

fn parse_remote(
    body: &str,
    cur: &semver::Version,
    key: &VerifyingKey,
) -> Result<Option<UpdateInfo>> {
    parse_remote_for(TARGET, body, cur, key)
}

fn parse_remote_for(
    target: Target,
    body: &str,
    cur: &semver::Version,
    key: &VerifyingKey,
) -> Result<Option<UpdateInfo>> {
    let invalid = |e: serde_json::Error| UpdateError::Invalid(e.to_string());
    let doc: serde_json::Value = serde_json::from_str(body).map_err(invalid)?;
    let (info, sig) = match target {
        Target::Windows => {
            let r: WindowsRelease = serde_json::from_value(doc).map_err(invalid)?;
            semver::Version::parse(&r.version).map_err(|e| UpdateError::Invalid(e.to_string()))?;
            if r.platform != "windows-x64" {
                return Ok(None);
            }
            let Some(exe) = r.exe.filter(|v| !v.is_null()) else {
                return Ok(None);
            };
            let exe: Artifact = serde_json::from_value(exe).map_err(invalid)?;
            let info = UpdateInfo {
                version: r.version,
                notes: r.notes,
                url: exe.url,
                size: exe.size,
                sha256: exe.sha256,
            };
            (info, r.sig)
        }
        Target::Linux => {
            let Some(l) = doc.get("linux").filter(|v| !v.is_null()) else {
                return Ok(None);
            };
            let l: LinuxRelease = serde_json::from_value(l.clone()).map_err(invalid)?;
            // The top-level notes, only if they are a string.
            let top_notes = doc.get("notes").and_then(|n| n.as_str()).unwrap_or("");
            let info = UpdateInfo {
                version: l.version,
                notes: l.notes.unwrap_or_else(|| top_notes.to_string()),
                url: l.url,
                size: l.size,
                sha256: l.sha256,
            };
            (info, l.sig)
        }
    };
    let remote =
        semver::Version::parse(&info.version).map_err(|e| UpdateError::Invalid(e.to_string()))?;
    if !verify_sig(key, target, &info.version, &info.sha256, &sig) {
        return Err(UpdateError::BadSignature);
    }
    if remote <= *cur {
        return Ok(None);
    }
    Ok(Some(info))
}

#[cfg(windows)]
fn updates_dir() -> Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| UpdateError::Invalid("LOCALAPPDATA not set".into()))?;
    Ok(base.join("MyEdit").join("updates"))
}

/// `$XDG_CACHE_HOME/myedit/updates` (default `~/.cache/myedit/updates`).
#[cfg(not(windows))]
fn updates_dir() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .ok_or_else(|| UpdateError::Invalid("HOME not set".into()))?;
    Ok(base.join("myedit").join("updates"))
}

fn download_name(version: &str) -> String {
    format!("MyEdit-{version}{DOWNLOAD_EXT}")
}

/// Download the exe into `%LOCALAPPDATA%\MyEdit\updates\MyEdit-<v>.exe`,
/// resuming a previous `.part` file via HTTP Range (Linux: the AppImage
/// into `~/.cache/myedit/updates`). `progress(done, total)`
/// is called as bytes arrive. Verifies size and sha256 before the final rename.
pub fn download(
    info: &UpdateInfo,
    progress: impl FnMut(u64, u64),
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    download_to(&updates_dir()?, info, progress, cancel)
}

fn download_to(
    dir: &Path,
    info: &UpdateInfo,
    mut progress: impl FnMut(u64, u64),
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let fin = dir.join(download_name(&info.version));
    let part = dir.join(format!("{}.part", download_name(&info.version)));
    let mut have = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if have > info.size {
        fs::remove_file(&part)?;
        have = 0;
    }

    if have < info.size {
        // At most one restart from scratch when the server answers a Range
        // request with an unexpected Content-Range.
        let mut attempts = 0;
        loop {
            attempts += 1;
            match fetch(info, &part, have, &mut progress, cancel)? {
                Fetch::Done => break,
                Fetch::BadRange if attempts < 2 => {
                    let _ = fs::remove_file(&part);
                    have = 0;
                }
                Fetch::BadRange => {
                    return Err(UpdateError::Integrity("unexpected Content-Range".into()))
                }
            }
        }
    }
    // Bytes complete: the caller can show "verifying" while hashing.
    progress(info.size, info.size);

    let size = fs::metadata(&part)?.len();
    if size != info.size {
        // Keep a short part for resume; drop an oversized one.
        if size > info.size {
            let _ = fs::remove_file(&part);
        }
        return Err(UpdateError::Integrity(format!(
            "size {size} != {}",
            info.size
        )));
    }
    let digest = sha256_file(&part)?;
    if !digest.eq_ignore_ascii_case(&info.sha256) {
        let _ = fs::remove_file(&part);
        return Err(UpdateError::Integrity("sha256 mismatch".into()));
    }
    if fin.exists() {
        fs::remove_file(&fin)?;
    }
    fs::rename(&part, &fin)?;
    Ok(fin)
}

enum Fetch {
    Done,
    /// A 206 answer whose Content-Range does not start at the resume offset.
    BadRange,
}

/// `bytes START-END/TOTAL` → START.
fn content_range_start(v: &str) -> Option<u64> {
    v.trim()
        .strip_prefix("bytes ")?
        .split('-')
        .next()?
        .trim()
        .parse()
        .ok()
}

/// Downloads into `part` from offset `have` (Range request when > 0).
fn fetch(
    info: &UpdateInfo,
    part: &Path,
    mut have: u64,
    progress: &mut impl FnMut(u64, u64),
    cancel: &AtomicBool,
) -> Result<Fetch> {
    let mut req = agent(Duration::from_secs(30)).get(&info.url);
    if have > 0 {
        req = req.set("Range", &format!("bytes={have}-"));
    }
    let resp = req
        .call()
        .map_err(|e| UpdateError::Network(e.to_string()))?;
    let mut file = if resp.status() == 206 {
        if resp.header("Content-Range").and_then(content_range_start) != Some(have) {
            return Ok(Fetch::BadRange);
        }
        OpenOptions::new().append(true).open(part)?
    } else {
        have = 0; // server ignored Range: restart
        File::create(part)?
    };
    let mut reader = resp.into_reader();
    let mut buf = vec![0u8; 64 * 1024];
    progress(have, info.size);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(UpdateError::Cancelled);
        }
        let n = reader
            .read(&mut buf)
            .map_err(|e| UpdateError::Network(e.to_string()))?;
        if n == 0 {
            break;
        }
        have += n as u64;
        if have > info.size {
            drop(file);
            let _ = fs::remove_file(part);
            return Err(UpdateError::Integrity(format!(
                "more than the announced {} bytes",
                info.size
            )));
        }
        file.write_all(&buf[..n])?;
        progress(have, info.size);
    }
    file.flush()?;
    Ok(Fetch::Done)
}

fn sha256_file(p: &Path) -> io::Result<String> {
    let mut f = File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

fn old_path(exe: &Path) -> PathBuf {
    let mut s: OsString = exe.as_os_str().to_owned();
    s.push(".old");
    PathBuf::from(s)
}

/// Replace `exe` with `new`, keeping the previous binary at `<exe>.old`.
/// Rolls back on failure. Testable core of [`apply_and_restart`] (Windows).
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn swap_files(exe: &Path, new: &Path) -> io::Result<()> {
    let old = old_path(exe);
    let _ = fs::remove_file(&old);
    let _ = fs::remove_file(healthy_marker(exe));
    fs::rename(exe, &old)?;
    let placed = fs::rename(new, exe).or_else(|_| fs::copy(new, exe).map(|_| ()));
    if let Err(e) = placed {
        let _ = fs::remove_file(exe);
        let _ = fs::rename(&old, exe);
        return Err(e);
    }
    let _ = fs::remove_file(new);
    Ok(())
}

/// Puts `<exe>.old` back in place of `exe` (nothing happens without one).
fn rollback(exe: &Path) {
    let old = old_path(exe);
    if old.exists() {
        let _ = fs::remove_file(exe);
        let _ = fs::rename(old, exe);
    }
}

/// The file an update replaces: the running exe on Windows, the AppImage
/// (`$APPIMAGE`) on Linux. `None` when this build cannot update itself.
fn installed_exe() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        appimage::running_appimage()
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::current_exe().ok()
    }
}

/// Whether [`apply_and_restart`] can install an update. False on Linux when
/// not running as an AppImage (distro package, `cargo run`): the app then
/// only announces the new version and its download link.
pub fn can_self_update() -> bool {
    installed_exe().is_some()
}

/// Swap the running exe (Linux: the AppImage file) for `downloaded` and
/// start it with `args` (pass `--` before file paths). The file is hashed
/// again first and must match `sha256` (it may have been altered since it
/// was downloaded). On `Ok(())` the caller must exit promptly. On error the
/// old file is restored.
pub fn apply_and_restart(downloaded: &Path, sha256: &str, args: &[OsString]) -> Result<()> {
    verify_file(downloaded, sha256)?;
    let exe = installed_exe()
        .ok_or_else(|| UpdateError::Invalid("not running as an installed build".into()))?;
    #[cfg(target_os = "linux")]
    appimage::replace(&exe, downloaded)?;
    #[cfg(not(target_os = "linux"))]
    swap_files(&exe, downloaded)?;
    if let Err(e) = Command::new(&exe).args(args).spawn() {
        rollback(&exe);
        return Err(e.into());
    }
    Ok(())
}

fn verify_file(p: &Path, sha256: &str) -> Result<()> {
    if sha256_file(p)?.eq_ignore_ascii_case(sha256) {
        Ok(())
    } else {
        Err(UpdateError::Integrity("sha256 mismatch".into()))
    }
}

/// Downloads modified this recently may belong to another running instance.
const RECENT: Duration = Duration::from_secs(10 * 60);

fn healthy_marker(exe: &Path) -> PathBuf {
    let mut s: OsString = old_path(exe).into_os_string();
    s.push(".ok");
    PathBuf::from(s)
}

/// Startup housekeeping; errors are ignored. `<exe>.old` (the previous
/// version, kept for rollback) is deleted only once this version has run
/// successfully on an earlier launch (see [`mark_healthy`]). Stale downloads
/// are removed, except `.part` files touched in the last 10 minutes.
pub fn cleanup_old() {
    if let Some(exe) = installed_exe() {
        cleanup_old_exe(&exe);
    }
    if let Ok(dir) = updates_dir() {
        cleanup_dir(&dir, SystemTime::now());
    }
}

/// Call once the app has been running fine for a while (e.g. 30 s): the next
/// launch may then delete `<exe>.old`.
pub fn mark_healthy() {
    if let Some(exe) = installed_exe() {
        mark_healthy_exe(&exe);
    }
}

fn mark_healthy_exe(exe: &Path) {
    if old_path(exe).exists() {
        let _ = fs::write(healthy_marker(exe), b"ok");
    }
}

fn cleanup_old_exe(exe: &Path) {
    let marker = healthy_marker(exe);
    if marker.exists() {
        let _ = fs::remove_file(old_path(exe));
        let _ = fs::remove_file(&marker);
    }
}

fn cleanup_dir(dir: &Path, now: SystemTime) {
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            let Some(name) = p.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            if !name.starts_with("MyEdit-") || !p.is_file() {
                continue;
            }
            let recent = e
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| now.duration_since(t).map_or(true, |age| age < RECENT));
            if name.ends_with(".part") && recent {
                continue;
            }
            let _ = fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use std::net::TcpListener;
    use std::sync::Arc;

    fn keypair() -> (SigningKey, VerifyingKey) {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let vk = sk.verifying_key();
        (sk, vk)
    }

    /// Windows signature (the historical `"{version}:{sha}"` message).
    fn sign(sk: &SigningKey, version: &str, sha: &str) -> String {
        sign_for(sk, Target::Windows, version, sha)
    }

    fn sign_for(sk: &SigningKey, target: Target, version: &str, sha: &str) -> String {
        hex::encode(
            sk.sign(signed_message(target, version, sha).as_bytes())
                .to_bytes(),
        )
    }

    /// A manifest as the server publishes it: Windows fields at the top
    /// level plus the `linux` object, both for `version` / `sha`.
    fn json(sk: &SigningKey, version: &str, sha: &str, platform: &str) -> String {
        let sig = sign(sk, version, sha);
        let lsig = sign_for(sk, Target::Linux, version, sha);
        format!(
            r#"{{"version":"{version}","notes":"n","platform":"{platform}","apk":{{"url":"u","size":1,"sha256":"x"}},"exe":{{"url":"http://h/e.exe","size":5,"sha256":"{sha}","extra":1}},"sig":"{sig}","patches":[],"future":true,"linux":{{"version":"{version}","url":"http://h/e.AppImage","size":5,"sha256":"{sha}","sig":"{lsig}"}}}}"#
        )
    }

    /// The manifest of a Windows-only release (before Linux builds existed).
    fn json_windows_only(sk: &SigningKey, version: &str, sha: &str) -> String {
        let sig = sign(sk, version, sha);
        format!(
            r#"{{"version":"{version}","notes":"n","platform":"windows-x64","exe":{{"url":"http://h/e.exe","size":5,"sha256":"{sha}"}},"sig":"{sig}"}}"#
        )
    }

    fn v(s: &str) -> semver::Version {
        semver::Version::parse(s).unwrap()
    }

    /// Tiny HTTP server: handler gets the raw request, returns the full response.
    fn serve(handler: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = Arc::new(handler);
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { break };
                let h = h.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let _ = s.write_all(&h(&req));
                });
            }
        });
        format!("http://{addr}")
    }

    fn resp(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
        let mut r = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
            body.len()
        )
        .into_bytes();
        r.extend_from_slice(body);
        r
    }

    /// A fresh temp directory, removed when dropped.
    struct TmpDir(PathBuf);

    impl std::ops::Deref for TmpDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for TmpDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tmp(name: &str) -> TmpDir {
        let d = std::env::temp_dir().join(format!("myedit-update-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        TmpDir(d)
    }

    #[test]
    fn real_public_key_parses() {
        let _ = verifying_key();
    }

    #[test]
    fn signature_ok_and_bad() {
        let (sk, vk) = keypair();
        let w = Target::Windows;
        let sig = hex::encode(sk.sign(b"0.2.0:abc").to_bytes());
        assert!(verify_sig(&vk, w, "0.2.0", "abc", &sig));
        assert!(!verify_sig(&vk, w, "0.2.1", "abc", &sig));
        assert!(!verify_sig(&vk, w, "0.2.0", "abd", &sig));
        assert!(!verify_sig(&vk, w, "0.2.0", "abc", "zz"));
        assert!(!verify_sig(&vk, w, "0.2.0", "abc", ""));
        // Platform-bound: the Windows message does not verify for Linux and
        // the Linux one does not verify for Windows.
        assert!(!verify_sig(&vk, Target::Linux, "0.2.0", "abc", &sig));
        let lsig = hex::encode(sk.sign(b"linux-x64:0.2.0:abc").to_bytes());
        assert!(verify_sig(&vk, Target::Linux, "0.2.0", "abc", &lsig));
        assert!(!verify_sig(&vk, w, "0.2.0", "abc", &lsig));
    }

    #[test]
    fn parse_newer_older_equal_and_extra_fields() {
        let (sk, vk) = keypair();
        let body = json(&sk, "0.1.1", "aa", "windows-x64");
        for (target, url) in [
            (Target::Windows, "http://h/e.exe"),
            (Target::Linux, "http://h/e.AppImage"),
        ] {
            let parse = |cur: &str| parse_remote_for(target, &body, &v(cur), &vk).unwrap();
            let info = parse("0.1.0").unwrap();
            assert_eq!(info.version, "0.1.1");
            assert_eq!(info.size, 5);
            assert_eq!(info.url, url);
            assert_eq!(info.notes, "n");
            assert!(parse("0.1.1").is_none());
            assert!(parse("0.1.10").is_none());
            let newer = json(&sk, "0.10.0", "aa", "windows-x64");
            assert!(parse_remote_for(target, &newer, &v("0.9.0"), &vk)
                .unwrap()
                .is_some());
        }
    }

    #[test]
    fn windows_ignores_the_linux_object() {
        // What an existing Windows build sees once Linux releases are added:
        // the same result as for a Windows-only manifest, whatever `linux` says.
        let (sk, vk) = keypair();
        let other = sign(&sk, "9.9.9", "cc");
        let with_linux = json_windows_only(&sk, "0.3.0", "aa").replace(
            r#""sig":"#,
            &format!(
                r#""linux":{{"version":"9.9.9","url":"http://h/x.AppImage","size":7,"sha256":"cc","sig":"{other}","extra":[1]}},"sig":"#
            ),
        );
        let a = parse_remote_for(Target::Windows, &with_linux, &v("0.2.0"), &vk).unwrap();
        let b = parse_remote_for(
            Target::Windows,
            &json_windows_only(&sk, "0.3.0", "aa"),
            &v("0.2.0"),
            &vk,
        )
        .unwrap();
        assert_eq!(a, b);
        assert_eq!(a.unwrap().url, "http://h/e.exe");
        // A malformed `linux` object does not break Windows either.
        let bad_linux = json_windows_only(&sk, "0.3.0", "aa").replace(
            r#""sig":"#,
            r#""linux":{"version":"x","sig":"zz","url":"u","size":1,"sha256":"q"},"sig":"#,
        );
        assert!(
            parse_remote_for(Target::Windows, &bad_linux, &v("0.2.0"), &vk)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn linux_reads_its_own_object() {
        let (sk, vk) = keypair();
        // Windows-only manifest: nothing for Linux.
        let win = json_windows_only(&sk, "0.3.0", "aa");
        assert!(parse_remote_for(Target::Linux, &win, &v("0.1.0"), &vk)
            .unwrap()
            .is_none());
        // Linux versioned separately from Windows, with its own notes.
        let lsig = sign_for(&sk, Target::Linux, "0.2.5", "dd");
        let body = win.replace(
            r#""sig":"#,
            &format!(
                r#""linux":{{"version":"0.2.5","url":"http://h/l.AppImage","size":9,"sha256":"dd","sig":"{lsig}","notes":"ln"}},"sig":"#
            ),
        );
        let info = parse_remote_for(Target::Linux, &body, &v("0.2.0"), &vk)
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                info.version.as_str(),
                info.url.as_str(),
                info.size,
                info.notes.as_str()
            ),
            ("0.2.5", "http://h/l.AppImage", 9, "ln")
        );
        // The top-level signature does not vouch for the Linux file.
        let forged = body.replace(&lsig, &sign(&sk, "0.3.0", "aa"));
        assert!(matches!(
            parse_remote_for(Target::Linux, &forged, &v("0.2.0"), &vk),
            Err(UpdateError::BadSignature)
        ));
    }

    #[test]
    fn windows_triple_copied_into_linux_is_rejected() {
        // A valid Windows release (version, sha256 and signature of the exe)
        // pasted into `linux`: the signature is bound to the platform.
        let (sk, vk) = keypair();
        let wsig = sign(&sk, "0.4.0", "ee");
        let body = json_windows_only(&sk, "0.4.0", "ee").replace(
            r#""sig":"#,
            &format!(
                r#""linux":{{"version":"0.4.0","url":"http://h/e.exe","size":5,"sha256":"ee","sig":"{wsig}"}},"sig":"#
            ),
        );
        assert!(matches!(
            parse_remote_for(Target::Linux, &body, &v("0.3.0"), &vk),
            Err(UpdateError::BadSignature)
        ));
        // The Windows build still accepts its own part of the same manifest.
        assert!(parse_remote_for(Target::Windows, &body, &v("0.3.0"), &vk)
            .unwrap()
            .is_some());
    }

    #[test]
    fn malformed_part_of_the_other_platform_is_ignored() {
        let (sk, vk) = keypair();
        let win = json_windows_only(&sk, "0.3.0", "aa");
        // Windows: `linux` of the wrong type or with missing/mistyped fields.
        for linux in [
            r#""linux":"0.9.0","#,
            r#""linux":[1,2],"#,
            r#""linux":{"version":1},"#,
            r#""linux":{"url":"u"},"#,
            r#""linux":{"version":"9.9.9","url":"u","size":"big","sha256":"q","sig":"zz"},"#,
            r#""linux":null,"#,
        ] {
            let body = win.replace(r#""sig":"#, &format!(r#"{linux}"sig":"#));
            assert!(
                parse_remote_for(Target::Windows, &body, &v("0.2.0"), &vk)
                    .unwrap()
                    .is_some(),
                "{linux}"
            );
        }
        // Linux: the Windows top level broken in every way.
        let lsig = sign_for(&sk, Target::Linux, "0.2.5", "dd");
        let linux = format!(
            r#""linux":{{"version":"0.2.5","url":"http://h/l.AppImage","size":9,"sha256":"dd","sig":"{lsig}"}}"#
        );
        for top in [
            format!(r#"{{{linux}}}"#),
            format!(r#"{{"version":7,"exe":"x","platform":[],"sig":{{}},"notes":5,{linux}}}"#),
            format!(r#"{{"version":"x.y","exe":{{"url":1}},{linux}}}"#),
        ] {
            let info = parse_remote_for(Target::Linux, &top, &v("0.2.0"), &vk)
                .unwrap()
                .unwrap_or_else(|| panic!("{top}"));
            assert_eq!(info.version, "0.2.5");
            assert_eq!(info.notes, "");
        }
        // Its own part malformed: an error (never a silent pass).
        for bad in [r#"{"linux":{"version":"0.2.5"}}"#, r#"{"linux":"x"}"#] {
            assert!(matches!(
                parse_remote_for(Target::Linux, bad, &v("0.2.0"), &vk),
                Err(UpdateError::Invalid(_))
            ));
        }
        assert!(matches!(
            parse_remote_for(Target::Windows, r#"{"linux":{}}"#, &v("0.2.0"), &vk),
            Err(UpdateError::Invalid(_))
        ));
    }

    #[test]
    fn wrong_platform_none_tampered_sig_err() {
        let (sk, vk) = keypair();
        assert!(parse_remote_for(
            Target::Windows,
            &json(&sk, "0.2.0", "aa", "android"),
            &v("0.1.0"),
            &vk
        )
        .unwrap()
        .is_none());
        let tampered = json(&sk, "0.2.0", "aa", "windows-x64")
            .replace("\"sha256\":\"aa\"", "\"sha256\":\"bb\"");
        for target in [Target::Windows, Target::Linux] {
            assert!(matches!(
                parse_remote_for(target, &tampered, &v("0.1.0"), &vk),
                Err(UpdateError::BadSignature)
            ));
        }
        assert!(matches!(
            parse_remote("not json", &v("0.1.0"), &vk),
            Err(UpdateError::Invalid(_))
        ));
    }

    #[test]
    fn check_status_distinguishes_unreachable_from_up_to_date() {
        let (sk, vk) = keypair();
        assert_eq!(
            check_status_at("http://127.0.0.1:1/", "0.0.1", &vk).unwrap(),
            CheckStatus::Unreachable
        );
        let url = serve(|_| resp("404 Not Found", "", b"{}"));
        assert_eq!(
            check_status_at(&url, "0.0.1", &vk).unwrap(),
            CheckStatus::Unreachable
        );
        let body = json(&sk, "0.1.1", "aa", PLATFORM);
        let url = serve(move |_| resp("200 OK", "", body.as_bytes()));
        assert_eq!(
            check_status_at(&url, "0.1.1", &vk).unwrap(),
            CheckStatus::UpToDate
        );
    }

    #[test]
    fn check_http_statuses() {
        let (sk, vk) = keypair();
        for st in ["403 Forbidden", "404 Not Found", "500 Oops"] {
            let url = serve(move |_| resp(st, "", br#"{"error":"x"}"#));
            assert!(check_at(&url, "0.0.1", &vk).unwrap().is_none(), "{st}");
        }
        let body = json(&sk, "0.1.1", "aa", PLATFORM);
        let url = serve(move |_| {
            resp(
                "200 OK",
                "Content-Type: application/json\r\n",
                body.as_bytes(),
            )
        });
        assert!(check_at(&url, "0.0.1", &vk).unwrap().is_some());
        // connection refused
        assert!(check_at("http://127.0.0.1:1/", "0.0.1", &vk)
            .unwrap()
            .is_none());
    }

    fn payload() -> Vec<u8> {
        (0..100_000u32).map(|i| (i % 251) as u8).collect()
    }

    fn info_for(url: String, data: &[u8]) -> UpdateInfo {
        UpdateInfo {
            version: "0.2.0".into(),
            notes: String::new(),
            url,
            size: data.len() as u64,
            sha256: hex::encode(Sha256::digest(data)),
        }
    }

    fn range_server(data: Vec<u8>) -> String {
        serve(move |req| {
            let start = req.lines().find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("range: bytes=")
                    .map(|r| r.trim_end_matches('-').parse::<usize>().unwrap())
            });
            match start {
                Some(s) => resp(
                    "206 Partial Content",
                    &format!(
                        "Content-Range: bytes {s}-{}/{}\r\n",
                        data.len() - 1,
                        data.len()
                    ),
                    &data[s..],
                ),
                None => resp("200 OK", "", &data),
            }
        })
    }

    #[test]
    fn download_resumes_with_range() {
        let data = payload();
        let dir = tmp("resume");
        fs::write(
            dir.join(format!("{}.part", download_name("0.2.0"))),
            &data[..30_000],
        )
        .unwrap();
        let info = info_for(range_server(data.clone()), &data);
        let mut first = None;
        let out = download_to(
            &dir,
            &info,
            |d, _| {
                first.get_or_insert(d);
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(first, Some(30_000));
        assert_eq!(fs::read(&out).unwrap(), data);
        assert_eq!(out.file_name().unwrap(), download_name("0.2.0").as_str());
        assert!(!dir
            .join(format!("{}.part", download_name("0.2.0")))
            .exists());
    }

    #[test]
    fn download_sha_mismatch_rejected() {
        let data = payload();
        let dir = tmp("sha");
        let mut info = info_for(range_server(data.clone()), &data);
        info.sha256 = "00".repeat(32);
        let r = download_to(&dir, &info, |_, _| {}, &AtomicBool::new(false));
        assert!(matches!(r, Err(UpdateError::Integrity(_))));
        assert!(!dir.join(download_name("0.2.0")).exists());
        assert!(!dir
            .join(format!("{}.part", download_name("0.2.0")))
            .exists());
    }

    #[test]
    fn download_cancel() {
        let data = payload();
        let dir = tmp("cancel");
        let info = info_for(range_server(data.clone()), &data);
        let r = download_to(&dir, &info, |_, _| {}, &AtomicBool::new(true));
        assert!(matches!(r, Err(UpdateError::Cancelled)));
    }

    #[test]
    fn swap_replaces_and_keeps_old() {
        let dir = tmp("swap");
        let (exe, new) = (dir.join("MyEdit.exe"), dir.join("new.exe"));
        fs::write(&exe, b"old").unwrap();
        fs::write(&new, b"new").unwrap();
        fs::write(dir.join("MyEdit.exe.old"), b"older").unwrap();
        swap_files(&exe, &new).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert_eq!(fs::read(dir.join("MyEdit.exe.old")).unwrap(), b"old");
        assert!(!new.exists());
    }

    #[test]
    fn swap_rolls_back_when_new_missing() {
        let dir = tmp("rollback");
        let exe = dir.join("MyEdit.exe");
        fs::write(&exe, b"old").unwrap();
        assert!(swap_files(&exe, &dir.join("missing.exe")).is_err());
        assert_eq!(fs::read(&exe).unwrap(), b"old");
        assert!(!dir.join("MyEdit.exe.old").exists());
    }

    #[test]
    fn rollback_restores_old_after_swap() {
        let dir = tmp("spawnfail");
        let (exe, new) = (dir.join("MyEdit.exe"), dir.join("new.exe"));
        fs::write(&exe, b"old").unwrap();
        fs::write(&new, b"new").unwrap();
        swap_files(&exe, &new).unwrap();
        rollback(&exe);
        assert_eq!(fs::read(&exe).unwrap(), b"old");
    }

    #[test]
    fn cleanup_removes_stale_downloads() {
        let dir = tmp("cleanup");
        fs::write(dir.join(download_name("0.2.0")), b"x").unwrap();
        fs::write(dir.join(format!("{}.part", download_name("0.2.0"))), b"x").unwrap();
        fs::write(dir.join("keep.txt"), b"x").unwrap();
        // A fresh .part may be another instance's download in progress.
        cleanup_dir(&dir, SystemTime::now());
        assert!(!dir.join(download_name("0.2.0")).exists());
        assert!(dir
            .join(format!("{}.part", download_name("0.2.0")))
            .exists());
        cleanup_dir(&dir, SystemTime::now() + Duration::from_secs(11 * 60));
        assert!(!dir
            .join(format!("{}.part", download_name("0.2.0")))
            .exists());
        assert!(dir.join("keep.txt").exists());
    }

    #[test]
    fn old_exe_survives_until_a_healthy_run() {
        let dir = tmp("healthy");
        let exe = dir.join("MyEdit.exe");
        fs::write(&exe, b"new").unwrap();
        fs::write(old_path(&exe), b"old").unwrap();
        cleanup_old_exe(&exe); // first launch of the new version
        assert!(old_path(&exe).exists());
        mark_healthy_exe(&exe); // ran fine for a while
        assert!(old_path(&exe).exists());
        cleanup_old_exe(&exe); // next launch
        assert!(!old_path(&exe).exists());
        assert!(!healthy_marker(&exe).exists());
        mark_healthy_exe(&exe); // nothing to mark without an .old
        assert!(!healthy_marker(&exe).exists());
    }

    #[test]
    fn download_aborts_when_server_sends_too_much() {
        let data = payload();
        let dir = tmp("oversize");
        let mut info = info_for(range_server(data.clone()), &data);
        info.size = 50_000;
        let r = download_to(&dir, &info, |_, _| {}, &AtomicBool::new(false));
        assert!(matches!(r, Err(UpdateError::Integrity(_))), "{r:?}");
        assert!(!dir
            .join(format!("{}.part", download_name("0.2.0")))
            .exists());
    }

    #[test]
    fn download_restarts_on_wrong_content_range() {
        let data = payload();
        let dir = tmp("badrange");
        fs::write(
            dir.join(format!("{}.part", download_name("0.2.0"))),
            &data[..30_000],
        )
        .unwrap();
        let body = data.clone();
        // Claims a 206 from offset 0 for a resume at 30000, then serves fully.
        let url = serve(move |req| {
            if req.to_ascii_lowercase().contains("range: bytes=") {
                resp(
                    "206 Partial Content",
                    &format!(
                        "Content-Range: bytes 0-{}/{}\r\n",
                        body.len() - 1,
                        body.len()
                    ),
                    &body,
                )
            } else {
                resp("200 OK", "", &body)
            }
        });
        let info = info_for(url, &data);
        let mut last = 0;
        let out = download_to(&dir, &info, |d, _| last = d, &AtomicBool::new(false)).unwrap();
        assert_eq!(fs::read(&out).unwrap(), data);
        assert_eq!(
            last,
            data.len() as u64,
            "reports completion before verifying"
        );
    }

    #[test]
    fn apply_rehashes_the_download() {
        let dir = tmp("rehash");
        let f = dir.join(download_name("0.2.0"));
        fs::write(&f, b"tampered").unwrap();
        let r = apply_and_restart(&f, &hex::encode(Sha256::digest(b"original")), &[]);
        assert!(matches!(r, Err(UpdateError::Integrity(_))), "{r:?}");
        assert_eq!(fs::read(&f).unwrap(), b"tampered");
    }

    #[test]
    #[ignore = "hits the live server"]
    fn live_check_is_graceful() {
        assert!(matches!(check("0.0.1"), Ok(None)));
    }
}
