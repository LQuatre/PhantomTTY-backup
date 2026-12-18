//! The session host: a small background process (`inalterm --session-host`) that owns the pseudoconsoles and the
//! shells in them, so a window can go away and a new one take the sessions over. inalterm updates this way without
//! ending a running program: the window detaches its sessions, the update replaces and restarts inalterm, and the new
//! window attaches to them again.
//!
//! The host runs from a copy outside the install folder (`%LOCALAPPDATA%\inalterm-host\<build>`), because an update
//! stops every process inside it. One host serves a user's logon session, at a named pipe only that user can open.
//! It ends a few seconds after its last session.
//!
//! Each session is one pipe connection, framed both ways (`kind: u8, length: u32 LE, payload`):
//! - to the host: `Spawn` (first; JSON) or `Attach` (first; the id), then `Input`, `Resize`, `Detach`, `Close`;
//! - from the host: `Ready` (the id), `Replay` (the state and recent output, once), `Output`, `Exit`, `Error`.
//!
//! A connection that ends without `Detach` closes its session: a closed window ends its shells as before. After
//! `Detach` the session waits the time asked for a window to attach, then ends.

#![cfg(windows)]

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE,
    HANDLE, HLOCAL, LocalFree, STILL_ACTIVE, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::{GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenSessionId, TokenUser};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT, WaitNamedPipeW,
};
use windows::Win32::System::Threading::{CreateEventW, GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken, WaitForSingleObject};
use windows::core::{PCWSTR, PWSTR};

use crate::conpty::{self, Console, Owned};
use crate::replay::Replay;

/// Bumped when the frames change: a window then starts a host of its own kind next to an older one.
const PROTOCOL: u32 = 1;
/// The most recent output a session keeps for a window that attaches.
const REPLAY_BYTES: usize = 4 * 1024 * 1024;
/// The longest frame accepted.
const MAX_FRAME: usize = 64 * 1024 * 1024;
/// How long the host lives with no session.
const IDLE_EXIT: Duration = Duration::from_secs(15);
/// The argument that runs inalterm as the host.
pub const ARG: &str = "--session-host";

// frames to the host
const SPAWN: u8 = 1;
const ATTACH: u8 = 2;
const INPUT: u8 = 3;
const RESIZE: u8 = 4;
const DETACH: u8 = 5;
const CLOSE: u8 = 6;
// frames from the host
const READY: u8 = 64;
const REPLAY: u8 = 65;
const OUTPUT: u8 = 66;
const EXIT: u8 = 67;
const ERROR: u8 = 68;

/// What a window asks the host to start.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpawnRequest {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

// ---- identity and the pipe's name ----------------------------------------------------------------------------------

/// This user's SID as text, and the logon session's id.
fn identity() -> io::Result<(String, u32)> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let token = Owned(token);
        let mut len = 0u32;
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut len);
        let mut buf = vec![0u8; len as usize];
        GetTokenInformation(token.0, TokenUser, Some(buf.as_mut_ptr().cast()), len, &mut len)?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text)?;
        let sid = text.to_string().unwrap_or_default();
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        let mut session = 0u32;
        let mut got = 0u32;
        GetTokenInformation(token.0, TokenSessionId, Some((&mut session as *mut u32).cast()), 4, &mut got)?;
        Ok((sid, session))
    }
}

fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

/// The pipe of build `build`'s host for this user and logon session. Each build has a host of its own: new shells go
/// to the newest, a session taken over after an update stays with the host that started it, and an older host ends
/// with its last session (so a host's fixes reach everyone without ending anything).
fn pipe_name(build: &str) -> io::Result<String> {
    static ID: OnceLock<Result<(String, u32), String>> = OnceLock::new();
    let (sid, session) = ID.get_or_init(|| identity().map_err(|e| e.to_string())).clone().map_err(io::Error::other)?;
    // an elevated window has a host of its own: its shells run as administrator, and no other window may reach them
    let admin = if elevated() { "-admin" } else { "" };
    Ok(format!(r"\\.\pipe\inalterm-host-{PROTOCOL}-{session}-{:016x}-{build}{admin}", fnv(&sid)))
}

/// Whether this process runs elevated (as administrator).
pub fn elevated() -> bool {
    static E: OnceLock<bool> = OnceLock::new();
    *E.get_or_init(|| unsafe {
        use windows::Win32::Security::{TOKEN_ELEVATION, TokenElevation};
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let token = Owned(token);
        let mut e = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        GetTokenInformation(token.0, TokenElevation, Some((&mut e as *mut TOKEN_ELEVATION).cast()), std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut len).is_ok()
            && e.TokenIsElevated != 0
    })
}

/// This build's name: its version, size and time, as the host folder and the pipe spell it.
pub fn build() -> String {
    static B: OnceLock<String> = OnceLock::new();
    B.get_or_init(|| {
        let exe = std::env::current_exe().ok();
        let meta = exe.as_ref().and_then(|e| std::fs::metadata(e).ok());
        let stamp = meta.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        format!("{}-{:x}-{:x}", env!("CARGO_PKG_VERSION"), meta.map_or(0, |m| m.len()), stamp)
    })
    .clone()
}

/// A session as a layout saves it: the build of the host that runs it, and its id there.
pub fn session_ref(build: &str, id: u64) -> String {
    format!("{build}#{id}")
}

fn parse_ref(r: &str) -> Option<(&str, u64)> {
    let (build, id) = r.rsplit_once('#')?;
    let ok = !build.is_empty() && build.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'));
    ok.then_some(())?;
    Some((build, id.parse().ok()?))
}

// ---- an overlapped pipe connection ---------------------------------------------------------------------------------

/// A pipe connection one thread can read while another writes (overlapped I/O, each call waiting for itself).
pub struct Conn {
    h: Owned,
    write: Mutex<Owned>,
}

impl Conn {
    fn new(h: HANDLE) -> io::Result<Conn> {
        let ev = unsafe { CreateEventW(None, true, false, None)? };
        Ok(Conn { h: Owned(h), write: Mutex::new(Owned(ev)) })
    }

    /// Writes all of `data` (frames are written whole: the lock keeps two from mixing).
    fn write_all(&self, data: &[u8]) -> io::Result<()> {
        let ev = self.write.lock().unwrap();
        let mut rest = data;
        while !rest.is_empty() {
            let chunk = &rest[..rest.len().min(1 << 20)];
            let mut ov = OVERLAPPED { hEvent: ev.0, ..Default::default() };
            let mut n = 0u32;
            unsafe {
                match WriteFile(self.h.0, Some(chunk), None, Some(&mut ov)) {
                    Ok(()) => {}
                    Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {}
                    Err(e) => return Err(e.into()),
                }
                GetOverlappedResult(self.h.0, &ov, &mut n, true)?;
            }
            if n == 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            rest = &rest[n as usize..];
        }
        Ok(())
    }

    fn send(&self, kind: u8, payload: &[u8]) -> io::Result<()> {
        let mut frame = Vec::with_capacity(5 + payload.len());
        frame.push(kind);
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        self.write_all(&frame)
    }
}

/// Reads frames off a connection, with a timeout: a read stays pending across calls, so nothing is lost when one
/// times out.
pub struct Frames {
    conn: Arc<Conn>,
    ev: Owned,
    ov: Box<OVERLAPPED>,
    rbuf: Box<[u8]>,
    pending: bool,
    buf: Vec<u8>,
    ended: bool,
}

/// One frame: its kind and payload.
pub struct Frame {
    pub kind: u8,
    pub payload: Vec<u8>,
}

// the OVERLAPPED's event is this reader's own and moves with it: one thread uses it at a time
unsafe impl Send for Frames {}

impl Frames {
    fn new(conn: Arc<Conn>) -> io::Result<Frames> {
        let ev = Owned(unsafe { CreateEventW(None, true, false, None)? });
        Ok(Frames { conn, ev, ov: Box::default(), rbuf: vec![0u8; 256 * 1024].into_boxed_slice(), pending: false, buf: Vec::new(), ended: false })
    }

    fn take_frame(&mut self) -> io::Result<Option<Frame>> {
        if self.buf.len() < 5 {
            return Ok(None);
        }
        let len = u32::from_le_bytes(self.buf[1..5].try_into().unwrap()) as usize;
        if len > MAX_FRAME {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
        }
        if self.buf.len() < 5 + len {
            return Ok(None);
        }
        let kind = self.buf[0];
        let payload = self.buf[5..5 + len].to_vec();
        self.buf.drain(..5 + len);
        Ok(Some(Frame { kind, payload }))
    }

    /// The next frame; `Ok(None)` when `wait_ms` passed first. An error once the other end is gone.
    pub fn next(&mut self, wait_ms: u32) -> io::Result<Option<Frame>> {
        loop {
            if let Some(f) = self.take_frame()? {
                return Ok(Some(f));
            }
            if self.ended {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if !self.pending {
                *self.ov = OVERLAPPED { hEvent: self.ev.0, ..Default::default() };
                match unsafe { ReadFile(self.conn.h.0, Some(&mut self.rbuf), None, Some(&mut *self.ov)) } {
                    Ok(()) => {}
                    Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {}
                    Err(_) => {
                        self.ended = true;
                        continue;
                    }
                }
                self.pending = true;
            }
            let mut n = 0u32;
            match unsafe { GetOverlappedResultEx(self.conn.h.0, &*self.ov, &mut n, wait_ms, false) } {
                Ok(()) => {
                    self.pending = false;
                    if n == 0 {
                        continue;
                    }
                    self.buf.extend_from_slice(&self.rbuf[..n as usize]);
                }
                Err(e) if e.code() == windows::core::HRESULT::from_win32(WAIT_TIMEOUT.0) => return Ok(None),
                Err(_) => {
                    self.pending = false;
                    self.ended = true;
                }
            }
        }
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        if self.pending {
            unsafe {
                let _ = CancelIoEx(self.conn.h.0, Some(&*self.ov));
                let mut n = 0u32;
                let _ = GetOverlappedResult(self.conn.h.0, &*self.ov, &mut n, true);
            }
        }
    }
}

// ---- the window's side ---------------------------------------------------------------------------------------------

/// A session in the host, as a window holds it.
pub struct Remote {
    pub id: u64,
    /// The build of the host that runs it.
    pub build: String,
    conn: Arc<Conn>,
}

impl Remote {
    /// What a layout saves to take it over later.
    pub fn session_ref(&self) -> String {
        session_ref(&self.build, self.id)
    }
}

/// What a window sends a session.
pub enum ToHost {
    Input(Vec<u8>),
    Resize(u16, u16),
    Detach(u32),
    Close,
}

impl Remote {
    pub fn send(&self, msg: ToHost) -> io::Result<()> {
        match msg {
            ToHost::Input(b) => self.conn.send(INPUT, &b),
            ToHost::Resize(c, r) => {
                let mut p = c.to_le_bytes().to_vec();
                p.extend_from_slice(&r.to_le_bytes());
                self.conn.send(RESIZE, &p)
            }
            ToHost::Detach(secs) => self.conn.send(DETACH, &secs.to_le_bytes()),
            ToHost::Close => self.conn.send(CLOSE, &[]),
        }
    }
}

/// What a window reads from a session.
pub enum FromHost {
    Output(Vec<u8>),
    Exit(Option<u32>),
}

/// The reading half of a session.
pub struct RemoteReader {
    frames: Frames,
}

impl RemoteReader {
    /// The next thing the session says; `Ok(None)` when `wait_ms` passed. An error once the session is gone.
    pub fn next(&mut self, wait_ms: u32) -> io::Result<Option<FromHost>> {
        loop {
            let Some(f) = self.frames.next(wait_ms)? else { return Ok(None) };
            match f.kind {
                OUTPUT | REPLAY => return Ok(Some(FromHost::Output(f.payload))),
                EXIT => {
                    let code = i64::from_le_bytes(f.payload.get(..8).and_then(|b| b.try_into().ok()).unwrap_or([0xff; 8]));
                    return Ok(Some(FromHost::Exit(u32::try_from(code).ok())));
                }
                _ => {}
            }
        }
    }
}

/// Opens a connection to build `build`'s host; `start` starts it first if it isn't running (this build's only).
fn connect(build: &str, start: bool) -> io::Result<Arc<Conn>> {
    let name = pipe_name(build)?;
    let w = wide(OsStr::new(&name));
    let mut started = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let h = unsafe {
            CreateFileW(PCWSTR(w.as_ptr()), (GENERIC_READ | GENERIC_WRITE).0, FILE_SHARE_NONE, None, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, None)
        };
        match h {
            Ok(h) => return Conn::new(h).map(Arc::new),
            Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => unsafe {
                let _ = WaitNamedPipeW(PCWSTR(w.as_ptr()), 1000);
            },
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => {
                if !start {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "that session host has ended"));
                }
                if !started {
                    start_host()?;
                    started = true;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(e) => return Err(e.into()),
        }
        if Instant::now() > deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "the session host did not answer"));
        }
    }
}

/// Waits for `Ready` and `Replay`.
fn handshake(conn: Arc<Conn>, build: &str) -> io::Result<(Remote, RemoteReader, Vec<u8>)> {
    let mut frames = Frames::new(conn.clone())?;
    let mut id = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
        let Some(f) = frames.next(left.max(1))? else { return Err(io::ErrorKind::TimedOut.into()) };
        match f.kind {
            READY => id = f.payload.get(..8).and_then(|b| b.try_into().ok()).map(u64::from_le_bytes),
            REPLAY => {
                let id = id.ok_or_else(|| io::Error::other("replay before ready"))?;
                return Ok((Remote { id, build: build.to_string(), conn }, RemoteReader { frames }, f.payload));
            }
            ERROR => return Err(io::Error::other(String::from_utf8_lossy(&f.payload).into_owned())),
            _ => {}
        }
        if Instant::now() > deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
    }
}

/// Starts a shell in the host.
pub fn spawn(req: &SpawnRequest) -> io::Result<(Remote, RemoteReader, Vec<u8>)> {
    let build = build();
    let conn = connect(&build, true)?;
    conn.send(SPAWN, &serde_json::to_vec(req).map_err(io::Error::other)?)?;
    handshake(conn, &build)
}

/// Takes over a session a window detached (`session` as `Remote::session_ref` wrote it). Fails when it has ended.
pub fn attach(session: &str) -> io::Result<(Remote, RemoteReader, Vec<u8>)> {
    let (build, id) = parse_ref(session).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a session"))?;
    let conn = connect(build, false)?;
    conn.send(ATTACH, &id.to_le_bytes())?;
    handshake(conn, build)
}

/// Whether windows use the host (`INALTERM_NO_HOST=1` keeps every shell in the window's own process).
pub fn enabled() -> bool {
    // (a unit test's exe is no inalterm: it cannot be the host)
    !cfg!(test) && std::env::var_os("INALTERM_NO_HOST").is_none_or(|v| v.is_empty() || v == "0")
}

/// The folder the host runs from: a copy of this build outside the install folder.
fn host_dir() -> io::Result<(PathBuf, PathBuf)> {
    let exe = std::env::current_exe()?;
    let from = exe.parent().ok_or_else(|| io::Error::other("no folder"))?.to_path_buf();
    let root = dirs::data_local_dir().ok_or_else(|| io::Error::other("no local app data"))?.join("inalterm-host");
    Ok((from, root.join(build())))
}

/// Copies this build to the host folder (once) and starts it there.
fn start_host() -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    let (from, dir) = host_dir()?;
    let exe_name = std::env::current_exe()?.file_name().map(|n| n.to_owned()).unwrap_or_else(|| "inalterm.exe".into());
    if !dir.join(&exe_name).is_file() {
        let tmp = dir.with_extension("tmp");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;
        std::fs::copy(from.join(&exe_name), tmp.join(&exe_name))?;
        for f in ["conpty.dll", "OpenConsole.exe"] {
            if from.join(f).is_file() {
                std::fs::copy(from.join(f), tmp.join(f))?;
            }
        }
        if std::fs::rename(&tmp, &dir).is_err() && !dir.join(&exe_name).is_file() {
            return Err(io::Error::other("could not set up the session host"));
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
    // A hidden console, and no new process group (that turns Ctrl+C off in everything the host starts); out of the
    // window's job when allowed, so the host outlives the window whatever started it
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let build = build();
    let run = |flags: u32| {
        std::process::Command::new(dir.join(&exe_name))
            .arg(ARG)
            .arg(&build)
            .current_dir(&dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(flags)
            .spawn()
    };
    run(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| run(CREATE_NO_WINDOW)).map(|_| ())
}

// ---- the host's side -----------------------------------------------------------------------------------------------

struct Session {
    console: Console,
    input: Mutex<Owned>,
    inner: Mutex<Inner>,
}

struct Inner {
    replay: Replay,
    /// The window attached now, and a count that tells one attachment from the next.
    client: Option<Arc<Conn>>,
    generation: u64,
    /// Detached: ends at this time unless a window attaches.
    detached_until: Option<Instant>,
    /// The shell ended, with its code when known.
    exit: Option<Option<u32>>,
}

fn sessions() -> &'static Mutex<HashMap<u64, Arc<Session>>> {
    static S: OnceLock<Mutex<HashMap<u64, Arc<Session>>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

/// Session ids are unique across hosts (a saved layout may name one of an earlier host).
fn next_id() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    (ms << 12) | (N.fetch_add(1, Ordering::Relaxed) & 0xfff)
}

fn exit_payload(code: Option<u32>) -> [u8; 8] {
    code.map_or(-1i64, i64::from).to_le_bytes()
}

impl Session {
    fn close(&self) {
        let console = self.console.clone();
        // closing can wait for the output to be read: the reader goes on meanwhile
        let _ = std::thread::Builder::new().name("host-close".into()).spawn(move || console.close());
    }
}

/// The security a pipe instance gets: this user and SYSTEM only.
struct PipeSecurity {
    sa: SECURITY_ATTRIBUTES,
    sd: PSECURITY_DESCRIPTOR,
}

impl PipeSecurity {
    fn new() -> io::Result<PipeSecurity> {
        let (sid, _) = identity()?;
        // elevated: a high integrity label, so a process of this user that is not elevated can neither read nor write it
        let label = if elevated() { "S:(ML;;NWNR;;;HI)" } else { "" };
        let sddl = wide(OsStr::new(&format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY){label}")));
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut sd, None)? };
        let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, bInheritHandle: false.into() };
        Ok(PipeSecurity { sa, sd })
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.sd.0)));
        }
    }
}

fn new_instance(name: &[u16], sec: &PipeSecurity, first: bool) -> io::Result<HANDLE> {
    let mut mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let h = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(mode.0),
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            256 * 1024,
            256 * 1024,
            0,
            Some(&sec.sa),
        )
    };
    if h.is_invalid() { Err(io::Error::last_os_error()) } else { Ok(h) }
}

fn accept(h: HANDLE) -> io::Result<()> {
    unsafe {
        let ev = Owned(CreateEventW(None, true, false, None)?);
        let mut ov = OVERLAPPED { hEvent: ev.0, ..Default::default() };
        match ConnectNamedPipe(h, Some(&mut ov)) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => Ok(()),
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                let mut n = 0u32;
                GetOverlappedResult(h, &ov, &mut n, true)?;
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// Runs build `build`'s host until it has had no session for a while. Returns at once when that host already runs.
pub fn run(build: &str) {
    // the host itself never ends on a console signal (a Ctrl+C meant for a shell must not take every session down);
    // the shells get Ctrl+C as usual (see `conpty::spawn`)
    unsafe extern "system" fn keep(event: u32) -> windows::core::BOOL {
        // Ctrl+C and Ctrl+Break: ignored; closing, logoff and shutdown: the default (end)
        (event <= 1).into()
    }
    unsafe {
        let _ = windows::Win32::System::Console::SetConsoleCtrlHandler(Some(keep), true);
    }
    let Ok(name) = pipe_name(build) else { return };
    let name = wide(OsStr::new(&name));
    let Ok(sec) = PipeSecurity::new() else { return };
    // the first instance can only be made by the first host: a second one leaves quietly
    let Ok(mut next) = new_instance(&name, &sec, true) else { return };
    prune_old_hosts(build);
    std::thread::Builder::new()
        .name("host-reaper".into())
        .spawn(|| {
            let mut idle_since = Some(Instant::now());
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let now = Instant::now();
                let list: Vec<Arc<Session>> = sessions().lock().unwrap().values().cloned().collect();
                for s in &list {
                    let expired = {
                        let i = s.inner.lock().unwrap();
                        i.client.is_none() && i.detached_until.is_some_and(|t| t <= now)
                    };
                    if expired {
                        s.close();
                    }
                }
                if list.is_empty() {
                    let since = *idle_since.get_or_insert(now);
                    if now - since >= IDLE_EXIT {
                        std::process::exit(0);
                    }
                } else {
                    idle_since = None;
                }
            }
        })
        .ok();
    loop {
        if accept(next).is_ok() {
            if let Ok(conn) = Conn::new(next) {
                let conn = Arc::new(conn);
                let _ = std::thread::Builder::new().name("host-client".into()).spawn(move || serve(conn));
            }
        } else {
            let _ = Owned(next);
        }
        match new_instance(&name, &sec, false) {
            Ok(h) => next = h,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(200));
                match new_instance(&name, &sec, false) {
                    Ok(h) => next = h,
                    Err(_) => return,
                }
            }
        }
    }
}

/// Removes copies of earlier builds no host runs from any more.
fn prune_old_hosts(build: &str) {
    let Some(root) = dirs::data_local_dir().map(|d| d.join("inalterm-host")) else { return };
    let mine = root.join(build);
    let Ok(dir) = std::fs::read_dir(&root) else { return };
    for e in dir.flatten() {
        let p = e.path();
        if p != mine && p.is_dir() {
            // a host still running from it keeps its exe locked, and the removal fails: fine
            let _ = std::fs::remove_file(p.join("inalterm.exe")).and_then(|_| std::fs::remove_dir_all(&p));
        }
    }
}

fn serve(conn: Arc<Conn>) {
    let Ok(mut frames) = Frames::new(conn.clone()) else { return };
    let Ok(Some(first)) = frames.next(10_000) else { return };
    let (id, session) = match first.kind {
        SPAWN => {
            let req: SpawnRequest = match serde_json::from_slice(&first.payload) {
                Ok(r) => r,
                Err(e) => {
                    let _ = conn.send(ERROR, e.to_string().as_bytes());
                    return;
                }
            };
            match start_session(&req) {
                Ok(s) => s,
                Err(e) => {
                    let _ = conn.send(ERROR, e.to_string().as_bytes());
                    return;
                }
            }
        }
        ATTACH => {
            let id = first.payload.get(..8).and_then(|b| b.try_into().ok()).map(u64::from_le_bytes).unwrap_or(0);
            let found = sessions().lock().unwrap().get(&id).cloned();
            match found {
                Some(s) if s.inner.lock().unwrap().client.is_none() => (id, s),
                _ => {
                    let _ = conn.send(ERROR, b"no such session");
                    return;
                }
            }
        }
        _ => return,
    };

    // attach: the replay and every later output go out under the same lock, in order
    let generation = {
        let mut i = session.inner.lock().unwrap();
        i.generation += 1;
        i.client = Some(conn.clone());
        i.detached_until = None;
        let ok = conn.send(READY, &id.to_le_bytes()).and_then(|_| conn.send(REPLAY, &i.replay.snapshot()));
        if let Some(code) = i.exit {
            let _ = conn.send(EXIT, &exit_payload(code));
        }
        if ok.is_err() {
            i.client = None;
        }
        i.generation
    };

    let mut detached = false;
    // development aid: with `INALTERM_PTY_LOG=<file>` (inherited from the window that started the host), what goes to
    // the shell is appended to `<file>.host.in`
    let mut log = std::env::var_os("INALTERM_PTY_LOG").and_then(|p| {
        let mut p = p;
        p.push(".host.in");
        std::fs::OpenOptions::new().append(true).create(true).open(p).ok()
    });
    loop {
        let f = match frames.next(INFINITE) {
            Ok(Some(f)) => f,
            Ok(None) => continue,
            Err(_) => break,
        };
        let frame_payload = f.payload.clone();
        match f.kind {
            INPUT => {
                if let Some(f) = &mut log {
                    let _ = std::io::Write::write_all(f, &frame_payload);
                }
                let input = session.input.lock().unwrap();
                let mut rest: &[u8] = &f.payload;
                while !rest.is_empty() {
                    let mut n = 0u32;
                    if unsafe { WriteFile(input.0, Some(rest), Some(&mut n), None) }.is_err() || n == 0 {
                        break;
                    }
                    rest = &rest[n as usize..];
                }
            }
            RESIZE if f.payload.len() >= 4 => {
                let cols = u16::from_le_bytes([f.payload[0], f.payload[1]]);
                let rows = u16::from_le_bytes([f.payload[2], f.payload[3]]);
                session.console.resize(cols, rows);
            }
            DETACH => {
                // the window lets go now, so another can attach at once
                let secs = f.payload.get(..4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes).unwrap_or(60).min(3600);
                detached = true;
                session.inner.lock().unwrap().detached_until = Some(Instant::now() + Duration::from_secs(secs as u64));
                break;
            }
            CLOSE => {
                session.close();
            }
            _ => {}
        }
    }
    // the window is gone: its session ends with it unless it detached
    let mut i = session.inner.lock().unwrap();
    if i.generation == generation {
        i.client = None;
        if !detached {
            drop(i);
            session.close();
        }
    }
}

fn start_session(req: &SpawnRequest) -> io::Result<(u64, Arc<Session>)> {
    let vars = crate::env::child_env(crate::env::user_environment(), std::env::vars_os(), &req.env);
    let block = crate::env::to_block(&vars);
    let cmdline = conpty::command_line(&req.program, &req.args);
    let spawned = conpty::spawn(&cmdline, req.cwd.as_deref().filter(|p| p.is_dir()), &block, req.cols.max(1), req.rows.max(1), conpty::api().flags())?;
    let id = next_id();
    let process = Arc::new(spawned.process);
    let session = Arc::new(Session {
        console: spawned.console.clone(),
        input: Mutex::new(spawned.input),
        inner: Mutex::new(Inner { replay: Replay::new(REPLAY_BYTES), client: None, generation: 0, detached_until: None, exit: None }),
    });
    sessions().lock().unwrap().insert(id, session.clone());

    // the shell ends: its pseudoconsole closes, so the output pipe ends after the last bytes
    let console = spawned.console.clone();
    let p = process.clone();
    std::thread::Builder::new().name("host-wait".into()).spawn(move || {
        unsafe { WaitForSingleObject(p.0, INFINITE) };
        console.close();
    })?;

    let s = session.clone();
    let output = spawned.output;
    std::thread::Builder::new().name("host-read".into()).spawn(move || {
        read_session(id, &s, output, &process);
    })?;
    Ok((id, session))
}

/// Reads a session's output into its replay and to its window, until the shell ends.
fn read_session(id: u64, s: &Session, output: Owned, process: &Owned) {
    let Ok(ev) = (unsafe { CreateEventW(None, true, false, None) }) else { return };
    let ev = Owned(ev);
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let mut ov = OVERLAPPED { hEvent: ev.0, ..Default::default() };
        let mut n = 0u32;
        let ok = unsafe {
            match ReadFile(output.0, Some(&mut buf), None, Some(&mut ov)) {
                Ok(()) => true,
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => true,
                Err(_) => false,
            }
        } && unsafe { GetOverlappedResult(output.0, &ov, &mut n, true) }.is_ok();
        if !ok {
            break;
        }
        if n == 0 {
            continue;
        }
        let chunk = &buf[..n as usize];
        let mut i = s.inner.lock().unwrap();
        i.replay.push(chunk);
        if let Some(c) = i.client.clone()
            && c.send(OUTPUT, chunk).is_err()
        {
            // the window went without a word: its reader ends the session (or keeps it, detached)
            i.client = None;
        }
    }
    let mut code = 0u32;
    let code = unsafe {
        WaitForSingleObject(process.0, 1000);
        (GetExitCodeProcess(process.0, &mut code).is_ok() && code != STILL_ACTIVE.0 as u32).then_some(code)
    };
    {
        let mut i = s.inner.lock().unwrap();
        i.exit = Some(code);
        if let Some(c) = i.client.clone() {
            let _ = c.send(EXIT, &exit_payload(code));
        }
    }
    sessions().lock().unwrap().remove(&id);
    let _ = ERROR_BROKEN_PIPE;
}

/// Whether `path` is inside the folder hosts run from (for tests and diagnostics).
pub fn is_host_copy(path: &Path) -> bool {
    dirs::data_local_dir().is_some_and(|d| path.starts_with(d.join("inalterm-host")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pipe_is_per_user_session_protocol_and_build() {
        let n = pipe_name("0.1.3-ab-cd").unwrap();
        assert!(n.starts_with(&format!(r"\\.\pipe\inalterm-host-{PROTOCOL}-")) && n.ends_with("-0.1.3-ab-cd"), "{n}");
        assert_ne!(n, pipe_name("0.1.4-ab-cd").unwrap());
    }

    #[test]
    fn session_refs() {
        let r = session_ref("0.1.3-2f4ba00-6b1fe2dd", 42);
        assert_eq!(parse_ref(&r), Some(("0.1.3-2f4ba00-6b1fe2dd", 42)));
        assert_eq!(parse_ref("x#y"), None);
        assert_eq!(parse_ref("..\\evil#1"), None);
        assert_eq!(parse_ref("12"), None);
    }

    fn read_until(reader: &mut RemoteReader, needle: &str, secs: u64) -> String {
        let mut text = String::new();
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until && !text.contains(needle) {
            if let Ok(Some(FromHost::Output(b))) = reader.next(200) {
                text.push_str(&String::from_utf8_lossy(&b));
            }
        }
        text
    }

    /// Against a running host (start inalterm first): a session survives its window, and takes input after it is
    /// taken over. `cargo test -p inal-term host_round_trip -- --ignored`
    #[test]
    #[ignore]
    fn host_round_trip() {
        let req = SpawnRequest { program: r"C:\Windows\System32\cmd.exe".into(), args: vec![], cwd: None, env: vec![], cols: 80, rows: 24 };
        let (remote, mut reader, _) = spawn(&req).expect("a running host");
        remote.send(ToHost::Input(b"echo first-%COMPUTERNAME:~0,0%one\r".to_vec())).unwrap();
        assert!(read_until(&mut reader, "first-one", 10).contains("first-one"));
        remote.send(ToHost::Detach(30)).unwrap();
        let r = remote.session_ref();
        drop(reader);
        drop(remote);
        std::thread::sleep(Duration::from_millis(300));
        let (remote, mut reader, replay) = attach(&r).expect("the detached session");
        assert!(String::from_utf8_lossy(&replay).contains("first-one"), "the replay has the earlier output");
        remote.send(ToHost::Input(b"echo second-%COMPUTERNAME:~0,0%two\r".to_vec())).unwrap();
        let after = read_until(&mut reader, "second-two", 10);
        assert!(after.contains("second-two"), "input reaches a taken-over session: {after:?}");
        remote.send(ToHost::Close).unwrap();
    }

    #[test]
    fn ids_are_unique() {
        let a = next_id();
        let b = next_id();
        assert_ne!(a, b);
    }
}
