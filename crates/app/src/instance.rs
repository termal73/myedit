//! Command line and single instance.
//!
//! `myedit [opciones] [archivo[:línea[:columna]]...]`. While a My Edit
//! window is running, a new launch forwards its files to that window and
//! exits (unless `--new-window`): the first window listens on a named pipe
//! (Windows, `\\.\pipe\MyEdit-…`, only the current user may open it and
//! the client checks the server runs as that user) or a Unix socket
//! (`$XDG_RUNTIME_DIR`, else a 0700 folder of the user in the temp folder;
//! mode 0600 and both ends check the peer's user). The endpoint name is
//! derived from the user's configuration folder, so each user (and each
//! redirected `APPDATA`, as in the e2e scripts) has its own.
//!
//! The protocol is one JSON line from the client (`{"files": [...],
//! "read_only": false}`) answered by `OK`, or `CL` when the window is
//! closing (the client then opens its own window).

use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

/// A file to open, optionally at a position (1-based).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileArg {
    pub path: PathBuf,
    #[serde(default)]
    pub line: Option<u64>,
    #[serde(default)]
    pub col: Option<u64>,
}

/// What a launch asks for (also the message forwarded to a running window).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launch {
    pub files: Vec<FileArg>,
    /// Open the files read-only (`-r`).
    #[serde(default)]
    pub read_only: bool,
    /// Always open a new window (`--new-window`); never forwarded.
    #[serde(skip)]
    pub new_window: bool,
}

pub enum Cli {
    Version,
    Help,
    /// `--mcp-stdio`: MCP bridge for external agents (main.rs).
    McpStdio,
    Open(Launch),
}

pub const HELP: &str = "Uso: myedit [opciones] [archivo[:línea[:columna]]...]

Abre los archivos indicados en pestañas. Si My Edit ya está abierto, los
archivos se abren en esa ventana.

Opciones:
  -r, --read-only    Abre los archivos en modo de solo lectura
  -n, --new-window   Abre una ventana nueva aunque ya haya una abierta
  --version, -V      Muestra la versión y sale
  --help, -h         Muestra esta ayuda y sale
  --mcp-stdio        Puente MCP por stdio para agentes externos (Claude Code…):
                     reenvía al servidor MCP de My Edit, que debe estar abierto
                     y con el servidor activado (Herramientas › IA)
  --                 Lo que sigue son archivos aunque empiecen por «-»

«archivo:12» abre en la línea 12 y «archivo:12:5» en la línea 12, columna 5.
También se aceptan enlaces «myedit://» y «file://» a archivos locales, p. ej.
myedit://open?file=C:/carpeta/a.txt&line=12&column=5.";

/// Splits a trailing `:line` or `:line:col` off `arg` when `arg` itself is
/// not an existing file but the part before is (`C:\a.txt:10:3`).
pub fn split_position(arg: &Path, exists: &dyn Fn(&Path) -> bool) -> FileArg {
    let whole = FileArg {
        path: arg.to_path_buf(),
        line: None,
        col: None,
    };
    if exists(arg) {
        return whole;
    }
    let Some(s) = arg.to_str() else {
        return whole;
    };
    let num = |t: &str| -> Option<u64> {
        (!t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
            .then(|| t.parse().ok())
            .flatten()
    };
    let try_split = |s: &str| -> Option<(String, u64)> {
        let (rest, n) = s.rsplit_once(':')?;
        Some((rest.to_string(), num(n)?))
    };
    if let Some((rest, b)) = try_split(s) {
        if let Some((path, a)) = try_split(&rest) {
            if !path.is_empty() && exists(Path::new(&path)) {
                return FileArg {
                    path: path.into(),
                    line: Some(a),
                    col: Some(b),
                };
            }
        }
        if !rest.is_empty() && exists(Path::new(&rest)) {
            return FileArg {
                path: rest.into(),
                line: Some(b),
                col: None,
            };
        }
    }
    whole
}

/// Parses the arguments (without the program name). Everything after `--`
/// is a file, even if it looks like an option; any other argument that is
/// not a known option (including a path starting with `-`) is a file too.
pub fn parse_args(args: impl IntoIterator<Item = OsString>, exists: &dyn Fn(&Path) -> bool) -> Cli {
    let mut l = Launch::default();
    let mut only_files = false;
    for a in args {
        if !only_files {
            match a.to_str() {
                Some("--") => {
                    only_files = true;
                    continue;
                }
                Some("--version" | "-V") => return Cli::Version,
                Some("--help" | "-h" | "/?") => return Cli::Help,
                Some("--mcp-stdio") => return Cli::McpStdio,
                Some("-r" | "--read-only" | "--solo-lectura") => {
                    l.read_only = true;
                    continue;
                }
                Some("-n" | "--new-window" | "--nueva-ventana") => {
                    l.new_window = true;
                    continue;
                }
                _ => {}
            }
        }
        // myedit:// and file:// links (shell, browsers, other programs);
        // a link that is not valid opens nothing.
        if let Some(s) = a.to_str().filter(|s| myedit_shell::uri::is_uri(s)) {
            if let Ok(u) = myedit_shell::uri::parse(s) {
                l.files.push(FileArg {
                    path: u.path,
                    line: u.line,
                    col: u.col,
                });
            }
            continue;
        }
        l.files.push(split_position(Path::new(&a), exists));
    }
    Cli::Open(l)
}

/// Makes the file paths absolute (they are resolved by another process).
pub fn absolutize(l: &mut Launch) {
    if let Ok(cwd) = std::env::current_dir() {
        for f in &mut l.files {
            if f.path.is_relative() {
                f.path = cwd.join(&f.path);
            }
        }
    }
}

/// FNV-1a, for endpoint names.
fn fnv(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// The endpoint id of `user` with `config_dir` at privilege level
/// `privilege` (`None`: the normal level, whose id is the one of earlier
/// versions; anything else, an unknown level included, gets its own).
fn endpoint_id(config_dir: Option<&Path>, user: &str, privilege: Option<&str>) -> String {
    let mut key = format!(
        "{}|{}",
        config_dir.map_or_else(String::new, |d| d.to_string_lossy().to_lowercase()),
        user
    );
    if let Some(p) = privilege {
        key.push('|');
        key.push_str(p);
    }
    format!("{:016x}", fnv(key.as_bytes()))
}

/// Where a running window listens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint(String);

impl Endpoint {
    /// The endpoint of the user owning `config_dir`.
    ///
    /// The privilege level is part of the name: a normal launch never
    /// reaches (hands its files to) an elevated window, nor an elevated
    /// launch a normal one.
    pub fn for_config(config_dir: Option<&Path>) -> Endpoint {
        let user = std::env::var("USERNAME")
            .or_else(|_| std::env::var("USER"))
            .unwrap_or_default();
        Endpoint::named(&endpoint_id(
            config_dir,
            &user,
            platform::privilege_tag().as_deref(),
        ))
    }

    pub fn named(id: &str) -> Endpoint {
        #[cfg(windows)]
        {
            Endpoint(format!(r"\\.\pipe\MyEdit-{id}"))
        }
        #[cfg(not(windows))]
        {
            Endpoint(
                platform::socket_dir()
                    .join(format!("myedit-{id}.sock"))
                    .to_string_lossy()
                    .into_owned(),
            )
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Largest message accepted by the server.
const MAX_MESSAGE: u64 = 1 << 20;

/// Longest wait for the other end of a connection (a client that never
/// sends, a server that never answers).
const IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Longest wait of a forwarding client: more than [`IO_TIMEOUT`], since the
/// window may first have to cut off another (silent) client.
const CLIENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Answer of a window that is closing: the client opens its own window.
const CLOSING: &[u8; 3] = b"CL\n";

/// Handles one connection: reads the request and answers `OK` if `on`
/// takes it, [`CLOSING`] otherwise (the window is closing, or about to:
/// the client opens its own).
fn serve_one(stream: &mut (impl Read + Write), on: &dyn Fn(Launch) -> bool) {
    let mut line = String::new();
    if BufReader::new(Read::by_ref(stream).take(MAX_MESSAGE))
        .read_line(&mut line)
        .is_err()
    {
        return;
    }
    let Ok(req) = serde_json::from_str::<Launch>(line.trim()) else {
        return;
    };
    let ans: &[u8] = if on(req) { b"OK\n" } else { CLOSING };
    let _ = stream.write_all(ans);
    let _ = stream.flush();
}

/// Sends `req` over an open connection and waits for the answer.
fn client_exchange(stream: &mut (impl Read + Write), req: &Launch) -> io::Result<()> {
    let mut msg = serde_json::to_string(req).map_err(io::Error::other)?;
    msg.push('\n');
    stream.write_all(msg.as_bytes())?;
    stream.flush()?;
    let mut ans = [0u8; 3];
    stream.read_exact(&mut ans)?;
    if &ans == b"OK\n" {
        Ok(())
    } else if &ans == CLOSING {
        Err(io::Error::other("la ventana abierta se está cerrando"))
    } else {
        Err(io::Error::other("respuesta inesperada"))
    }
}

/// The listening side, owned by the first window.
pub struct Server {
    rx: Receiver<Launch>,
    /// Whether the window is closing. Held while a request is checked and
    /// queued, so once [`Server::set_closing`] returns every launch is
    /// either already in the queue or will be refused (never accepted
    /// after the window's last look at the queue).
    closing: Arc<Mutex<bool>>,
}

/// The value behind `m`, even if a thread panicked holding it.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Server {
    /// Starts listening on `ep`; `notify` runs (on the server thread) after
    /// each request is queued (the app asks for a repaint). Fails if another
    /// window already listens there.
    pub fn start(ep: &Endpoint, notify: Box<dyn Fn() + Send>) -> io::Result<Server> {
        let (tx, rx) = channel();
        let closing = Arc::new(Mutex::new(false));
        let c2 = Arc::clone(&closing);
        platform::listen(ep, move |req| {
            let ok = {
                let closing = lock(&c2);
                !*closing && tx.send(req).is_ok()
            };
            if ok {
                notify();
            }
            ok
        })?;
        Ok(Server { rx, closing })
    }

    /// While closing, new launches are refused (they open their own
    /// window instead of being lost with this one). After
    /// `set_closing(true)` returns, no launch is accepted that a following
    /// [`Server::try_recv`] would not see.
    pub fn set_closing(&self, closing: bool) {
        *lock(&self.closing) = closing;
    }

    /// The next forwarded launch, if any.
    pub fn try_recv(&self) -> Option<Launch> {
        self.rx.try_recv().ok()
    }
}

/// Forwards `req` to the window listening on `ep`. `Ok` means it was
/// delivered; an error means there is no such window (or it does not
/// answer) and this process should open its own.
pub fn forward(ep: &Endpoint, req: &Launch) -> io::Result<()> {
    platform::forward(ep, req)
}

/// Command line that opens `l` in a new window of its own.
pub fn relaunch_args(l: &Launch) -> Vec<OsString> {
    let mut a: Vec<OsString> = vec!["--new-window".into()];
    if l.read_only {
        a.push("--read-only".into());
    }
    a.push("--".into());
    for f in &l.files {
        let mut p = f.path.clone().into_os_string();
        if let Some(line) = f.line {
            p.push(format!(":{line}"));
            if let Some(col) = f.col {
                p.push(format!(":{col}"));
            }
        }
        a.push(p);
    }
    a
}

/// Opens `l` in a new process (a launch this window accepted but can no
/// longer show: it is going away).
#[cfg(not(test))]
pub fn relaunch(l: &Launch) -> io::Result<()> {
    std::process::Command::new(std::env::current_exe()?)
        .args(relaunch_args(l))
        .spawn()
        .map(drop)
}

#[cfg(test)]
thread_local! {
    /// What [`relaunch`] would have started (tests never spawn).
    pub static RELAUNCHED: std::cell::RefCell<Vec<Launch>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub fn relaunch(l: &Launch) -> io::Result<()> {
    RELAUNCHED.with(|r| r.borrow_mut().push(l.clone()));
    Ok(())
}

#[cfg(windows)]
mod platform {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        EqualSid, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
        TokenIntegrityLevel, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
        PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
        PIPE_WAIT,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::{client_exchange, serve_one, Endpoint, Launch, CLIENT_TIMEOUT, IO_TIMEOUT};

    /// How often a timed-out I/O is cancelled again until it returns.
    const CANCEL_RETRY: Duration = Duration::from_millis(20);

    /// A handle closed on drop.
    struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: a handle we opened and nobody else closes.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// The user (SID bytes) a process token belongs to.
    fn token_user(process: HANDLE) -> io::Result<Vec<u32>> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: valid process handle; `token` receives a new handle.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Owned(token);
        let mut len = 0u32;
        // SAFETY: size query (fails with the needed length).
        unsafe { GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut len) };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        // u64 storage: TOKEN_USER needs pointer alignment.
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `buf` holds `len` bytes.
        if unsafe {
            GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // The SID lives inside `buf`; copy its bytes out.
        // SAFETY: GetTokenInformation(TokenUser) fills a TOKEN_USER.
        let sid = unsafe { (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid };
        let start = buf.as_ptr() as usize;
        let off = (sid as usize)
            .checked_sub(start)
            .filter(|o| *o < len as usize);
        let Some(off) = off else {
            return Err(io::Error::other("SID fuera del bloque"));
        };
        // SAFETY: `buf` is `len` bytes long and `off < len`.
        let bytes = unsafe {
            std::slice::from_raw_parts((start as *const u8).add(off), len as usize - off)
        };
        // Copied into u32 storage (SIDs hold 32-bit sub-authorities).
        let mut out = vec![0u32; bytes.len().div_ceil(4)];
        // SAFETY: `out` has room for `bytes`.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.as_mut_ptr().cast(), bytes.len())
        };
        Ok(out)
    }

    /// Mandatory integrity level (RID: 0x2000 medium, 0x3000 high...) of
    /// a process.
    pub(super) fn integrity_rid(process: HANDLE) -> io::Result<u32> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: valid process handle; `token` receives a new handle.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Owned(token);
        let mut len = 0u32;
        // SAFETY: size query (fails with the needed length).
        unsafe {
            GetTokenInformation(
                token.0,
                TokenIntegrityLevel,
                std::ptr::null_mut(),
                0,
                &mut len,
            )
        };
        if len == 0 || len > 4096 {
            return Err(io::Error::other("nivel de integridad no disponible"));
        }
        // u64 storage: TOKEN_MANDATORY_LABEL needs pointer alignment.
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `buf` holds `len` bytes.
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenIntegrityLevel,
                buf.as_mut_ptr().cast(),
                len,
                &mut len,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: GetTokenInformation(TokenIntegrityLevel) fills a
        // TOKEN_MANDATORY_LABEL whose SID points inside `buf` (alive here).
        unsafe {
            let sid = (*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid;
            if sid.is_null() || IsValidSid(sid) == 0 {
                return Err(io::Error::other("SID de integridad no válido"));
            }
            let n = *GetSidSubAuthorityCount(sid);
            if n == 0 {
                return Err(io::Error::other("SID de integridad no válido"));
            }
            Ok(*GetSidSubAuthority(sid, u32::from(n) - 1))
        }
    }

    /// The integrity level of this process for the endpoint name: `None`
    /// at medium (the normal level), its RID otherwise, and a tag of its
    /// own when it cannot be read (never the medium name).
    pub fn privilege_tag() -> Option<String> {
        // SAFETY: pseudo handle of this process.
        tag_of(integrity_rid(unsafe { GetCurrentProcess() }).ok())
    }

    pub(super) fn tag_of(rid: Option<u32>) -> Option<String> {
        const MEDIUM: u32 = 0x2000;
        match rid {
            Some(MEDIUM) => None,
            Some(r) => Some(format!("il{r:x}")),
            None => Some("il-desconocido".into()),
        }
    }

    fn same_sid(a: &[u32], b: &[u32]) -> bool {
        // SAFETY: both hold valid SIDs (from token_user).
        unsafe { EqualSid(a.as_ptr() as *mut _, b.as_ptr() as *mut _) != 0 }
    }

    /// Security attributes allowing only the current user (owner-only
    /// DACL, protected from inheritance). Freed on drop.
    struct OwnerOnly {
        sd: PSECURITY_DESCRIPTOR,
        attrs: SECURITY_ATTRIBUTES,
    }

    impl OwnerOnly {
        fn new() -> io::Result<OwnerOnly> {
            // SAFETY: pseudo handle of this process.
            let me = token_user(unsafe { GetCurrentProcess() })?;
            let mut s: *mut u16 = std::ptr::null_mut();
            // SAFETY: `me` is a valid SID; `s` receives a LocalAlloc'ed string.
            if unsafe { ConvertSidToStringSidW(me.as_ptr() as *mut _, &mut s) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `s` is NUL-terminated.
            let sid = unsafe {
                let n = (0..).take_while(|&i| *s.add(i) != 0).count();
                let v = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
                LocalFree(s.cast());
                v
            };
            let sddl: Vec<u16> = format!("O:{sid}D:P(A;;GA;;;{sid})")
                .encode_utf16()
                .chain([0])
                .collect();
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            // SAFETY: NUL-terminated SDDL; `sd` receives a LocalAlloc'ed SD.
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(OwnerOnly {
                sd,
                attrs: SECURITY_ATTRIBUTES {
                    nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd,
                    bInheritHandle: 0,
                },
            })
        }
    }

    impl Drop for OwnerOnly {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSecurityDescriptor...
            unsafe { LocalFree(self.sd) };
        }
    }

    fn create(name: &[u16], first: bool) -> io::Result<File> {
        let mut flags = PIPE_ACCESS_DUPLEX;
        if first {
            flags |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let sa = OwnerOnly::new()?;
        // SAFETY: `name` is NUL-terminated; `sa` outlives the call.
        let h = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                flags,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                4096,
                4096,
                0,
                &sa.attrs,
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh handle we own.
        Ok(unsafe { File::from_raw_handle(h as RawHandle) })
    }

    /// Runs `f` (blocking I/O on `h`), cancelling that I/O after `limit`.
    ///
    /// The I/O is synchronous: its buffer lives in `f`, which only returns
    /// once the kernel is done with it, and `h` stays open until the
    /// watchdog is joined. One `CancelIoEx` is not enough, though: it can
    /// run between two reads (nothing pending, `ERROR_NOT_FOUND`) or just
    /// before `f` issues its next call, which would then block for good.
    /// So after the limit the watchdog keeps cancelling until `f` returns.
    fn with_timeout<T>(h: RawHandle, limit: Duration, f: impl FnOnce() -> T) -> T {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let hv = h as usize;
        let watchdog = std::thread::Builder::new()
            .name("myedit-instance-timeout".into())
            .spawn(move || {
                use std::sync::mpsc::RecvTimeoutError::Timeout;
                if let Err(Timeout) = rx.recv_timeout(limit) {
                    loop {
                        // SAFETY: the handle stays open until this thread
                        // is joined below; cancelling I/O on it is harmless.
                        unsafe {
                            windows_sys::Win32::System::IO::CancelIoEx(
                                hv as HANDLE,
                                std::ptr::null(),
                            )
                        };
                        // Done (or the caller is gone): stop.
                        if !matches!(rx.recv_timeout(CANCEL_RETRY), Err(Timeout)) {
                            break;
                        }
                    }
                }
            });
        let r = f();
        let _ = tx.send(());
        if let Ok(w) = watchdog {
            let _ = w.join();
        }
        r
    }

    pub fn listen(ep: &Endpoint, on: impl Fn(Launch) -> bool + Send + 'static) -> io::Result<()> {
        let name: Vec<u16> = ep.as_str().encode_utf16().chain([0]).collect();
        let first = create(&name, true)?;
        std::thread::Builder::new()
            .name("myedit-instance".into())
            .spawn(move || {
                let mut pipe = first;
                loop {
                    // SAFETY: valid pipe handle, synchronous mode.
                    let ok = unsafe {
                        ConnectNamedPipe(pipe.as_raw_handle() as _, std::ptr::null_mut())
                    } != 0
                        || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
                    // The next instance exists before this one is served, so
                    // a client never finds the name missing.
                    let Ok(next) = create(&name, false) else {
                        return;
                    };
                    if ok {
                        // A client that never sends (or reads) is cut off.
                        let h = pipe.as_raw_handle();
                        with_timeout(h, IO_TIMEOUT, || serve_one(&mut pipe, &on));
                        // SAFETY: valid pipe handle.
                        unsafe { DisconnectNamedPipe(pipe.as_raw_handle() as _) };
                    }
                    pipe = next;
                }
            })?;
        Ok(())
    }

    /// The window at the other end must run as this user (anybody could
    /// have created a pipe with that name first).
    fn check_server(pipe: &File) -> io::Result<()> {
        let mut pid = 0u32;
        // SAFETY: valid pipe handle.
        if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle() as _, &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: plain call; the handle is closed by `Owned`.
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        let h = Owned(h);
        let theirs = token_user(h.0)?;
        // SAFETY: pseudo handle of this process.
        let mine = token_user(unsafe { GetCurrentProcess() })?;
        if !same_sid(&theirs, &mine) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "la ventana que escucha pertenece a otro usuario",
            ));
        }
        // Same level too (the name already says so; a process of another
        // level may have taken it first).
        // SAFETY: pseudo handle of this process.
        if integrity_rid(h.0)? != integrity_rid(unsafe { GetCurrentProcess() })? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "la ventana que escucha tiene otro nivel de privilegios",
            ));
        }
        Ok(())
    }

    pub fn forward(ep: &Endpoint, req: &Launch) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut f = loop {
            // Identification only: the server cannot act as this user.
            match OpenOptions::new()
                .read(true)
                .write(true)
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(ep.as_str())
            {
                Ok(f) => break f,
                Err(e)
                    if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(e) => return Err(e),
            }
        };
        check_server(&f)?;
        allow_foreground();
        let h = f.as_raw_handle();
        with_timeout(h, CLIENT_TIMEOUT, || client_exchange(&mut f, req))
    }

    /// Lets the running window come to the front when it gets the files.
    fn allow_foreground() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};
        // SAFETY: plain call; failure is harmless.
        unsafe {
            AllowSetForegroundWindow(ASFW_ANY);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::Read;

        /// A read issued only after the limit (when a single cancel found
        /// nothing pending) is still cut off.
        #[test]
        fn timeout_cancels_io_started_late() {
            let name = format!(
                r"\\.\pipe\MyEdit-late-{}-{}",
                std::process::id(),
                crate::insert::uuid_v4()
            );
            let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
            let _server = create(&wide, true).unwrap();
            let mut client = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&name)
                .unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let h = client.as_raw_handle();
                let r = with_timeout(h, Duration::from_millis(50), || {
                    std::thread::sleep(Duration::from_millis(250));
                    let mut b = [0u8; 4];
                    client.read(&mut b)
                });
                let _ = tx.send(r.is_err());
            });
            let failed = rx.recv_timeout(Duration::from_secs(10));
            assert_eq!(failed, Ok(true), "the late read was not cancelled");
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

    use super::{client_exchange, serve_one, Endpoint, Launch, CLIENT_TIMEOUT, IO_TIMEOUT};

    fn euid() -> u32 {
        // SAFETY: plain call.
        unsafe { libc::geteuid() }
    }

    /// The socket folder already depends on the effective user (root
    /// included): no extra tag.
    pub fn privilege_tag() -> Option<String> {
        None
    }

    /// A folder only this user can enter: ours, a directory (not a link),
    /// no access for group or others.
    fn is_private_dir(d: &Path) -> bool {
        std::fs::symlink_metadata(d)
            .is_ok_and(|m| m.is_dir() && m.uid() == euid() && m.mode() & 0o077 == 0)
    }

    /// Folder of the socket: `$XDG_RUNTIME_DIR` (private to the user by
    /// spec, checked) or a 0700 folder of this user in the temp folder.
    pub fn socket_dir() -> std::path::PathBuf {
        if let Some(d) = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .filter(|d| d.is_absolute() && is_private_dir(d))
        {
            return d;
        }
        std::env::temp_dir().join(format!("myedit-{}", euid()))
    }

    /// Creates the socket's folder (0700) if needed and checks it is
    /// private (another user may have created it first).
    fn ensure_private_dir(d: &Path) -> io::Result<()> {
        match std::fs::DirBuilder::new().mode(0o700).create(d) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        if is_private_dir(d) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("la carpeta {} no es privada de este usuario", d.display()),
            ))
        }
    }

    /// The user at the other end of a connection.
    #[cfg(target_os = "linux")]
    fn peer_uid(s: &UnixStream) -> io::Result<u32> {
        let mut cred: libc::ucred = libc::ucred {
            pid: 0,
            uid: u32::MAX,
            gid: u32::MAX,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `cred` is a ucred of `len` bytes.
        let r = unsafe {
            libc::getsockopt(
                s.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(cred.uid)
    }

    #[cfg(not(target_os = "linux"))]
    fn peer_uid(s: &UnixStream) -> io::Result<u32> {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: plain call on a connected socket.
        if unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(uid)
    }

    fn same_user(s: &UnixStream) -> io::Result<()> {
        if peer_uid(s)? == euid() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "el otro extremo pertenece a otro usuario",
            ))
        }
    }

    /// Binds with permissions 0600 from the start (no window where the
    /// socket is open to others).
    fn bind_private(path: &Path) -> io::Result<UnixListener> {
        // SAFETY: plain calls; the mask is restored right after.
        let old = unsafe { libc::umask(0o177) };
        let r = UnixListener::bind(path);
        unsafe { libc::umask(old) };
        r
    }

    pub fn listen(ep: &Endpoint, on: impl Fn(Launch) -> bool + Send + 'static) -> io::Result<()> {
        let path = Path::new(ep.as_str());
        if let Some(d) = path.parent() {
            ensure_private_dir(d)?;
        }
        let listener = match bind_private(path) {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                if UnixStream::connect(path).is_ok() {
                    return Err(e); // another window listens there
                }
                // Stale socket of a window that crashed.
                let _ = std::fs::remove_file(path);
                bind_private(path)?
            }
            Err(e) => return Err(e),
        };
        std::thread::Builder::new()
            .name("myedit-instance".into())
            .spawn(move || {
                for mut s in listener.incoming().flatten() {
                    if same_user(&s).is_err() {
                        continue;
                    }
                    let _ = s.set_read_timeout(Some(IO_TIMEOUT));
                    let _ = s.set_write_timeout(Some(IO_TIMEOUT));
                    serve_one(&mut s, &on);
                }
            })?;
        Ok(())
    }

    pub fn forward(ep: &Endpoint, req: &Launch) -> io::Result<()> {
        let mut s = UnixStream::connect(ep.as_str())?;
        same_user(&s)?;
        s.set_read_timeout(Some(CLIENT_TIMEOUT))?;
        s.set_write_timeout(Some(CLIENT_TIMEOUT))?;
        client_exchange(&mut s, req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn links_open_files_at_a_position() {
        let (link, path) = if cfg!(windows) {
            ("myedit:///C:/datos/a%20b.txt:12:5", r"C:\datos\a b.txt")
        } else {
            ("myedit:///datos/a%20b.txt:12:5", "/datos/a b.txt")
        };
        let f = files(&[link, "otro.txt"]);
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].path, Path::new(path));
        assert_eq!((f[0].line, f[0].col), (Some(12), Some(5)));
        // Invalid or remote links open nothing.
        assert!(files(&["myedit://open?line=3"]).is_empty());
        assert!(files(&["file://servidor/recurso/a.txt"]).is_empty());
    }

    fn files(args: &[&str]) -> Vec<FileArg> {
        let exists = |p: &Path| p.to_str().is_some_and(|s| s.ends_with(".txt"));
        match parse_args(args.iter().map(OsString::from), &exists) {
            Cli::Open(l) => l.files,
            Cli::Version => vec![FileArg {
                path: "<version>".into(),
                ..Default::default()
            }],
            Cli::Help => vec![FileArg {
                path: "<help>".into(),
                ..Default::default()
            }],
            Cli::McpStdio => vec![FileArg {
                path: "<mcp>".into(),
                ..Default::default()
            }],
        }
    }

    fn fa(p: &str, line: Option<u64>, col: Option<u64>) -> FileArg {
        FileArg {
            path: p.into(),
            line,
            col,
        }
    }

    #[test]
    fn options_positions_and_double_dash() {
        assert_eq!(files(&["--version"])[0].path, Path::new("<version>"));
        assert_eq!(files(&["--mcp-stdio"])[0].path, Path::new("<mcp>"));
        assert_eq!(
            files(&["--", "--mcp-stdio"])[0].path,
            Path::new("--mcp-stdio")
        );
        assert_eq!(
            files(&["--", "--version", "-r"]),
            [fa("--version", None, None), fa("-r", None, None)]
        );
        assert_eq!(
            files(&["a.txt:12", r"C:\x\b.txt:3:7", "c.txt", "d.log:5"]),
            [
                fa("a.txt", Some(12), None),
                fa(r"C:\x\b.txt", Some(3), Some(7)),
                fa("c.txt", None, None),
                fa("d.log:5", None, None),
            ]
        );
        let exists = |_: &Path| false;
        match parse_args(["-r", "--new-window", "x.txt"].map(OsString::from), &exists) {
            Cli::Open(l) => {
                assert!(l.read_only && l.new_window);
                assert_eq!(l.files, [fa("x.txt", None, None)]);
            }
            _ => panic!("expected files"),
        }
    }

    #[test]
    fn endpoint_depends_on_the_config_folder() {
        let a = Endpoint::for_config(Some(Path::new(r"C:\Users\a\AppData\Roaming\MyEdit")));
        let b = Endpoint::for_config(Some(Path::new(r"C:\Temp\sandbox\appdata\MyEdit")));
        assert_ne!(a, b);
        assert_eq!(
            a,
            Endpoint::for_config(Some(Path::new(r"c:\users\a\appdata\roaming\myedit")))
        );
    }

    /// The privilege level is part of the name; the normal level keeps
    /// the name of earlier versions.
    #[test]
    fn endpoint_depends_on_the_privilege_level() {
        let d = Some(Path::new(r"C:\Users\a\AppData\Roaming\MyEdit"));
        let normal = endpoint_id(d, "a", None);
        let high = endpoint_id(d, "a", Some("il3000"));
        let unknown = endpoint_id(d, "a", Some("il-desconocido"));
        assert_ne!(normal, high);
        assert_ne!(normal, unknown);
        assert_ne!(high, unknown);
        assert_eq!(
            normal,
            format!("{:016x}", fnv(br"c:\users\a\appdata\roaming\myedit|a"))
        );
        assert_eq!(high, endpoint_id(d, "a", Some("il3000")));
        #[cfg(windows)]
        {
            assert_eq!(platform::tag_of(Some(0x2000)), None);
            assert_eq!(platform::tag_of(Some(0x3000)).as_deref(), Some("il3000"));
            assert_eq!(platform::tag_of(Some(0x4000)).as_deref(), Some("il4000"));
            assert!(platform::tag_of(None).is_some());
            // This process can read its own level.
            // SAFETY: pseudo handle of this process.
            let rid = platform::integrity_rid(unsafe {
                windows_sys::Win32::System::Threading::GetCurrentProcess()
            });
            assert!(rid.is_ok(), "{rid:?}");
        }
    }

    #[test]
    fn launches_are_forwarded_to_the_running_window() {
        let ep = Endpoint::named(&format!(
            "test-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        // Nobody listens yet: forwarding fails, so a new window would open.
        let req = Launch {
            files: vec![fa("/tmp/uno.txt", Some(4), Some(2))],
            read_only: true,
            new_window: false,
        };
        assert!(forward(&ep, &req).is_err());
        let hits = Arc::new(AtomicUsize::new(0));
        let h2 = Arc::clone(&hits);
        let server = Server::start(
            &ep,
            Box::new(move || {
                h2.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap();
        // A second listener on the same endpoint is refused.
        assert!(Server::start(&ep, Box::new(|| {})).is_err());
        for i in 0..3 {
            let mut r = req.clone();
            r.files[0].line = Some(i);
            forward(&ep, &r).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got = Vec::new();
        while got.len() < 3 && Instant::now() < deadline {
            match server.try_recv() {
                Some(l) => got.push(l),
                None => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert_eq!(got.len(), 3);
        assert!(got[0].read_only);
        assert_eq!(got[2].files[0].line, Some(2));
        assert_eq!(got[1].files[0].path, Path::new("/tmp/uno.txt"));
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        // A closing window refuses: the new launch opens its own window.
        server.set_closing(true);
        assert!(forward(&ep, &req).is_err());
        assert!(server.try_recv().is_none());
        server.set_closing(false);
        forward(&ep, &req).unwrap();
        assert!(
            server.try_recv().is_some() || {
                std::thread::sleep(Duration::from_millis(200));
                server.try_recv().is_some()
            }
        );
    }

    /// Launches racing with `set_closing(true)`: each one the window
    /// accepted (`Ok` for the client) is in the queue drained right after
    /// closing was set; none arrives later. The others were refused.
    #[test]
    fn closing_never_accepts_a_launch_it_will_not_see() {
        let ep = Endpoint::named(&format!(
            "race-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        let server = Server::start(&ep, Box::new(|| {})).unwrap();
        let clients: Vec<_> = (0..8)
            .map(|i| {
                let ep = ep.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(i * 5));
                    let req = Launch {
                        files: vec![fa(&format!("/tmp/{i}.txt"), None, None)],
                        ..Default::default()
                    };
                    forward(&ep, &req).is_ok()
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(15));
        server.set_closing(true);
        let mut drained = 0;
        while server.try_recv().is_some() {
            drained += 1;
        }
        let accepted = clients
            .into_iter()
            .map(|c| c.join().unwrap())
            .filter(|ok| *ok)
            .count();
        assert_eq!(accepted, drained, "a launch accepted after closing");
        assert!(server.try_recv().is_none());
    }

    /// A relaunch opens the same files at the same positions.
    #[test]
    fn relaunch_command_line_round_trips() {
        let dir = std::env::temp_dir();
        let l = Launch {
            files: vec![
                FileArg {
                    path: dir.join("a.txt"),
                    line: Some(3),
                    col: Some(9),
                },
                FileArg {
                    path: dir.join("-b.txt"),
                    line: Some(7),
                    col: None,
                },
                FileArg {
                    path: dir.join("c.txt"),
                    line: None,
                    col: None,
                },
            ],
            read_only: true,
            new_window: false,
        };
        let exists = |p: &Path| p.to_str().is_some_and(|s| s.ends_with(".txt"));
        match parse_args(relaunch_args(&l), &exists) {
            Cli::Open(back) => {
                assert!(back.new_window && back.read_only);
                assert_eq!(back.files, l.files);
            }
            _ => panic!("expected files"),
        }
    }

    /// A closing window answers `CL` (the client opens its own window).
    #[test]
    fn closing_window_answers_closing() {
        let mut buf = std::io::Cursor::new(Vec::new());
        struct Duplex<'a>(&'a [u8], &'a mut std::io::Cursor<Vec<u8>>);
        impl Read for Duplex<'_> {
            fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
                self.0.read(b)
            }
        }
        impl Write for Duplex<'_> {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.1.write(b)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let req = b"{\"files\":[]}\n";
        serve_one(&mut Duplex(req, &mut buf), &|_| false);
        assert_eq!(buf.get_ref().as_slice(), CLOSING);
        let mut answer = Duplex(CLOSING, &mut std::io::Cursor::new(Vec::new()));
        let e = client_exchange(&mut answer, &Launch::default()).unwrap_err();
        assert!(e.to_string().contains("cerrando"));
    }

    /// A client that connects and never sends cannot block the window:
    /// the next launch is still served.
    #[test]
    fn a_silent_client_does_not_block_the_server() {
        let ep = Endpoint::named(&format!(
            "silent-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        let server = Server::start(&ep, Box::new(|| {})).unwrap();
        #[cfg(windows)]
        let silent = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(ep.as_str())
            .unwrap();
        #[cfg(unix)]
        let silent = std::os::unix::net::UnixStream::connect(ep.as_str()).unwrap();
        let t0 = Instant::now();
        forward(&ep, &Launch::default()).unwrap();
        assert!(t0.elapsed() < Duration::from_secs(10));
        drop(silent);
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.try_recv().is_none() {
            assert!(Instant::now() < deadline, "launch not delivered");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The socket lives in a folder only this user can enter.
    #[cfg(unix)]
    #[test]
    fn unix_socket_is_private() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let ep = Endpoint::named(&format!(
            "priv-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        let _server = Server::start(&ep, Box::new(|| {})).unwrap();
        let p = Path::new(ep.as_str());
        let dir = std::fs::metadata(p.parent().unwrap()).unwrap();
        assert_eq!(dir.permissions().mode() & 0o077, 0);
        let sock = std::fs::metadata(p).unwrap();
        assert_eq!(sock.mode() & 0o077, 0);
        assert_eq!(sock.uid(), unsafe { libc::geteuid() });
    }
}
