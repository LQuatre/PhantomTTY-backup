//! The terminal engine: alacritty_terminal's `Term` and parser, fed from the PTY on a background thread. On Windows
//! inalterm drives ConPTY itself (see `conpty`); elsewhere alacritty's PTY event loop does it. Everything the engine
//! reports, and every folder the shell reports, comes to the view through one channel.

use std::borrow::Cow;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Osc52, Term};
use alacritty_terminal::vte::ansi::CursorStyle;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};

#[cfg(windows)]
pub use self::win::Io;
#[cfg(not(windows))]
pub use self::unix::Io;

/// What the engine tells the view.
pub enum EngineEvent {
    Term(Event),
    /// The shell reported its working folder (OSC 7 / OSC 9;9).
    Cwd(PathBuf),
    /// OSC 9 / OSC 777 notification.
    Notify { title: String, body: String },
    /// OSC 7501 program status report.
    Status(crate::status::Report),
    /// OSC 133;A: a prompt started (ends `working` and `blocked` status records).
    Prompt,
}

/// What the view and the PTY reader share.
#[derive(Default)]
pub struct Shared {
    /// ConPTY asked for win32-input-mode (`CSI ? 9001 h`).
    pub win32_input: AtomicBool,
    /// The theme's terminal colours, for answering colour queries (OSC 4/10/11/12) off the UI thread.
    pub theme: Mutex<Option<inal_ui::TerminalColors>>,
    /// A cell's size in pixels, for size queries.
    pub cell_px: Mutex<(u16, u16)>,
    /// Replies to queries the parser met, in order, written after the chunk is parsed.
    replies: Mutex<Vec<Event>>,
    /// A wakeup is on its way to the view: no second one until the view took it (one repaint per batch of output).
    pub wake_pending: AtomicBool,
    /// A session's earlier output is being replayed (a window attached): its queries were answered long ago and its
    /// bells rang, so neither happens again.
    pub replaying: AtomicBool,
}

/// Sends the terminal's events to the view; cloned into the `Term` and the PTY loop. With `Shared` (Windows), replies
/// to queries (`PtyWrite`, colour and size requests) are kept for the PTY reader, which writes them straight to the
/// shell: no round trip through the UI thread (a program waiting for its DA1 answer is not held up by a busy frame).
#[derive(Clone)]
pub struct Listener(UnboundedSender<EngineEvent>, Option<Arc<Shared>>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        if let Some(shared) = &self.1 {
            if shared.replaying.load(std::sync::atomic::Ordering::Relaxed)
                && matches!(event, Event::PtyWrite(_) | Event::ColorRequest(..) | Event::TextAreaSizeRequest(_) | Event::Bell)
            {
                return;
            }
            if matches!(event, Event::PtyWrite(_) | Event::ColorRequest(..) | Event::TextAreaSizeRequest(_)) {
                shared.replies.lock().unwrap().push(event);
                return;
            }
            if matches!(event, Event::Wakeup) && shared.wake_pending.swap(true, std::sync::atomic::Ordering::AcqRel) {
                return;
            }
        }
        let _ = self.0.unbounded_send(EngineEvent::Term(event));
    }
}

/// The answer to XTVERSION (`CSI > q`): `DCS > | name version ST`.
pub fn xtversion() -> String {
    format!("\x1bP>|inalterm {}\x1b\\", env!("CARGO_PKG_VERSION"))
}

/// The terminal's options: scrollback, cursor, the kitty keyboard protocol on, OSC 52 copy only (never read).
pub fn config(scrollback: usize, cursor: CursorStyle) -> Config {
    Config { scrolling_history: scrollback, default_cursor_style: cursor, kitty_keyboard: true, osc52: Osc52::OnlyCopy, ..Config::default() }
}

/// The grid's size in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// How the engine starts.
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Set on top of the base environment, in order (later wins).
    pub env: Vec<(String, String)>,
    pub scrollback: usize,
    pub cursor: CursorStyle,
}

pub struct Engine {
    pub term: Arc<FairMutex<Term<Listener>>>,
    pub shared: Arc<Shared>,
    io: Io,
    size: GridSize,
}

impl Engine {
    /// Starts the shell in a PTY of `size` cells (`cell_px` is a cell's size in pixels, for programs that ask).
    pub fn spawn(
        launch: &Launch,
        size: GridSize,
        cell_px: (u16, u16),
        theme: Option<inal_ui::TerminalColors>,
    ) -> io::Result<(Engine, UnboundedReceiver<EngineEvent>)> {
        let (tx, rx) = unbounded();
        let shared = Arc::new(Shared { theme: Mutex::new(theme), cell_px: Mutex::new(cell_px), ..Default::default() });
        let listener = Listener(tx.clone(), cfg!(windows).then(|| shared.clone()));
        let config = config(launch.scrollback, launch.cursor);
        let term = Arc::new(FairMutex::new(Term::new(config, &size, listener.clone())));
        let io = Io::spawn(launch, size, cell_px, term.clone(), listener, tx, shared.clone())?;
        Ok((Engine { term, shared, io, size }, rx))
    }

    /// Takes over session `id` of the session host (a window detached it): its recent output is replayed into a
    /// fresh grid of `size`, then the program redraws for the new window.
    #[cfg(windows)]
    pub fn attach(
        session: &str,
        scrollback: usize,
        cursor: CursorStyle,
        size: GridSize,
        cell_px: (u16, u16),
        theme: Option<inal_ui::TerminalColors>,
    ) -> io::Result<(Engine, UnboundedReceiver<EngineEvent>)> {
        let (tx, rx) = unbounded();
        let shared = Arc::new(Shared { theme: Mutex::new(theme), cell_px: Mutex::new(cell_px), ..Default::default() });
        let listener = Listener(tx.clone(), Some(shared.clone()));
        let term = Arc::new(FairMutex::new(Term::new(config(scrollback, cursor), &size, listener.clone())));
        let io = Io::attach(session, size, term.clone(), listener, tx, shared.clone())?;
        Ok((Engine { term, shared, io, size }, rx))
    }

    /// This terminal's session in the session host, as a layout saves it (`None` when the shell runs in this process).
    pub fn session(&self) -> Option<String> {
        self.io.session()
    }

    /// Leaves the session running in the host for `keep_secs` for another window to take over; dropping the engine
    /// then no longer ends it. False when there is nothing to detach (the shell runs in this process).
    pub fn detach(&self, keep_secs: u32) -> bool {
        self.io.detach(keep_secs)
    }

    /// Bytes for the shell (typed keys, a paste, a reply to a query).
    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let bytes = bytes.into();
        if !bytes.is_empty() {
            self.io.write(bytes);
        }
    }

    pub fn size(&self) -> GridSize {
        self.size
    }

    /// New size: the grid reflows and the PTY is told.
    pub fn resize(&mut self, size: GridSize, cell_px: (u16, u16)) {
        if size == self.size {
            return;
        }
        self.size = size;
        *self.shared.cell_px.lock().unwrap() = cell_px;
        self.term.lock().resize(size);
        self.io.resize(window_size(size, cell_px));
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.io.shutdown();
    }
}

pub fn window_size(size: GridSize, cell_px: (u16, u16)) -> WindowSize {
    WindowSize {
        num_lines: size.rows.min(u16::MAX as usize) as u16,
        num_cols: size.cols.min(u16::MAX as usize) as u16,
        cell_width: cell_px.0.max(1),
        cell_height: cell_px.1.max(1),
    }
}

#[cfg(windows)]
mod win {
    use std::borrow::Cow;
    use std::io;
    use std::os::windows::process::ExitStatusExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Sender, channel};
    use std::time::Instant;

    use alacritty_terminal::event::{Event, EventListener, WindowSize};
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::sync::FairMutex;
    use alacritty_terminal::term::Term;
    use alacritty_terminal::vte::ansi::Processor;
    use futures::channel::mpsc::UnboundedSender;
    use windows::Win32::Foundation::{ERROR_IO_PENDING, STILL_ACTIVE, WAIT_TIMEOUT};
    use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED};
    use windows::Win32::System::Threading::{CreateEventW, GetExitCodeProcess, INFINITE, WaitForSingleObject};

    use super::{EngineEvent, GridSize, Launch, Listener, Shared};
    use crate::conpty::{self, Console, Owned};
    use crate::host::{self, FromHost, Remote, RemoteReader, SpawnRequest, ToHost};
    use crate::osc::{Found, OscScanner};

    /// Bytes read from ConPTY at a time.
    const READ_SIZE: usize = 256 * 1024;

    /// Where the shell runs: a pseudoconsole of this process, or a session of the session host.
    pub enum Io {
        Local { console: Console, input: Sender<Cow<'static, [u8]>> },
        Remote { remote: Arc<Remote>, out: Sender<ToHost>, detached: AtomicBool },
    }

    /// What the reader gets from its source.
    enum Got {
        Data,
        Timeout,
        End,
    }

    /// The output side of a shell, read with a timeout (a synchronized update the program never ends is still shown).
    trait Source {
        fn read(&mut self, wait_ms: u32, out: &mut Vec<u8>) -> Got;
        fn exit_code(&mut self) -> Option<u32>;
    }

    struct LocalSource {
        output: Owned,
        process: Arc<Owned>,
        ev: Owned,
        ov: Box<OVERLAPPED>,
        buf: Vec<u8>,
        pending: bool,
    }

    // the OVERLAPPED's event is ours and moves with it: the reader thread is its only user
    unsafe impl Send for LocalSource {}

    impl Source for LocalSource {
        fn read(&mut self, wait_ms: u32, out: &mut Vec<u8>) -> Got {
            if !self.pending {
                *self.ov = OVERLAPPED { hEvent: self.ev.0, ..Default::default() };
                match unsafe { ReadFile(self.output.0, Some(&mut self.buf), None, Some(&mut *self.ov)) } {
                    Ok(()) => {}
                    Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {}
                    Err(_) => return Got::End,
                }
                self.pending = true;
            }
            let mut n = 0u32;
            match unsafe { GetOverlappedResultEx(self.output.0, &*self.ov, &mut n, wait_ms, false) } {
                Ok(()) => {
                    self.pending = false;
                    out.clear();
                    out.extend_from_slice(&self.buf[..n as usize]);
                    Got::Data
                }
                Err(e) if e.code() == windows::core::HRESULT::from_win32(WAIT_TIMEOUT.0) => Got::Timeout,
                Err(_) => {
                    self.pending = false;
                    Got::End
                }
            }
        }

        fn exit_code(&mut self) -> Option<u32> {
            let mut code = 0u32;
            unsafe {
                WaitForSingleObject(self.process.0, 1000);
                (GetExitCodeProcess(self.process.0, &mut code).is_ok() && code != STILL_ACTIVE.0 as u32).then_some(code)
            }
        }
    }

    impl Drop for LocalSource {
        fn drop(&mut self) {
            if self.pending {
                unsafe {
                    let _ = CancelIoEx(self.output.0, Some(&*self.ov));
                    let mut n = 0u32;
                    let _ = GetOverlappedResult(self.output.0, &*self.ov, &mut n, true);
                }
            }
        }
    }

    struct RemoteSource {
        reader: RemoteReader,
        code: Option<u32>,
    }

    impl Source for RemoteSource {
        fn read(&mut self, wait_ms: u32, out: &mut Vec<u8>) -> Got {
            match self.reader.next(wait_ms) {
                Ok(Some(FromHost::Output(b))) => {
                    *out = b;
                    Got::Data
                }
                // the host sends the exit after the last output
                Ok(Some(FromHost::Exit(code))) => {
                    self.code = code;
                    Got::End
                }
                Ok(None) => Got::Timeout,
                Err(_) => Got::End,
            }
        }

        fn exit_code(&mut self) -> Option<u32> {
            self.code
        }
    }

    impl Io {
        pub fn spawn(
            launch: &Launch,
            size: GridSize,
            _cell_px: (u16, u16),
            term: Arc<FairMutex<Term<Listener>>>,
            listener: Listener,
            tx: UnboundedSender<EngineEvent>,
            shared: Arc<Shared>,
        ) -> io::Result<Io> {
            let cols = size.cols.min(i16::MAX as usize) as u16;
            let rows = size.rows.min(i16::MAX as usize) as u16;
            if host::enabled() {
                let req = SpawnRequest { program: launch.program.clone(), args: launch.args.clone(), cwd: launch.cwd.clone(), env: launch.env.clone(), cols, rows };
                match host::spawn(&req) {
                    Ok((remote, reader, replay)) => return Ok(Self::remote(remote, reader, replay, false, term, listener, tx, shared)),
                    Err(e) => log::warn!("the session host is not available ({e}); the shell runs in this process"),
                }
            }
            Self::local(launch, cols, rows, term, listener, tx, shared)
        }

        /// Takes over a detached session of the host.
        pub fn attach(
            session: &str,
            size: GridSize,
            term: Arc<FairMutex<Term<Listener>>>,
            listener: Listener,
            tx: UnboundedSender<EngineEvent>,
            shared: Arc<Shared>,
        ) -> io::Result<Io> {
            let (remote, reader, replay) = host::attach(session)?;
            let io = Self::remote(remote, reader, replay, true, term, listener, tx, shared);
            // the program redraws for this window: ConPTY repaints the screen when its width changes
            let cols = size.cols.min(i16::MAX as usize) as u16;
            let rows = size.rows.min(i16::MAX as usize) as u16;
            if let Io::Remote { out, .. } = &io {
                let _ = out.send(ToHost::Resize(cols.saturating_sub(1).max(1), rows));
                let _ = out.send(ToHost::Resize(cols, rows));
            }
            Ok(io)
        }

        #[allow(clippy::too_many_arguments)]
        fn remote(
            remote: Remote,
            reader: RemoteReader,
            replay: Vec<u8>,
            attached: bool,
            term: Arc<FairMutex<Term<Listener>>>,
            listener: Listener,
            tx: UnboundedSender<EngineEvent>,
            shared: Arc<Shared>,
        ) -> Io {
            let remote = Arc::new(remote);
            // writer: one thread sends everything, in order (a paste is not held up by the UI, nor mixed with a resize)
            let (out_tx, out_rx) = channel::<ToHost>();
            let r = remote.clone();
            let _ = std::thread::Builder::new().name("inalterm-host-write".into()).spawn(move || {
                for msg in out_rx {
                    if r.send(msg).is_err() {
                        return;
                    }
                }
            });
            let write_tx = out_tx.clone();
            let write = move |b: Cow<'static, [u8]>| {
                let _ = write_tx.send(ToHost::Input(b.into_owned()));
            };
            let source = RemoteSource { reader, code: None };
            let replay = (attached && !replay.is_empty()).then_some(replay);
            let _ = std::thread::Builder::new()
                .name("inalterm-pty-read".into())
                .spawn(move || read_loop(source, replay, term, listener, tx, shared, write));
            Io::Remote { remote, out: out_tx, detached: AtomicBool::new(false) }
        }

        fn local(
            launch: &Launch,
            cols: u16,
            rows: u16,
            term: Arc<FairMutex<Term<Listener>>>,
            listener: Listener,
            tx: UnboundedSender<EngineEvent>,
            shared: Arc<Shared>,
        ) -> io::Result<Io> {
            let vars = crate::env::child_env(crate::env::user_environment(), std::env::vars_os(), &launch.env);
            let block = crate::env::to_block(&vars);
            let cmdline = conpty::command_line(&launch.program, &launch.args);
            let spawned = conpty::spawn(&cmdline, launch.cwd.as_deref(), &block, cols, rows, conpty::api().flags())?;
            let process = Arc::new(spawned.process);

            // writer: blocking writes off the UI thread (a big paste can wait on ConPTY)
            let (in_tx, in_rx) = channel::<Cow<'static, [u8]>>();
            let input = spawned.input;
            std::thread::Builder::new().name("inalterm-pty-write".into()).spawn(move || {
                let input = input;
                // development aid: with `INALTERM_PTY_LOG=<file>`, what is written goes to `<file>.in`
                let mut log = std::env::var_os("INALTERM_PTY_LOG").and_then(|p| {
                    let mut p = p;
                    p.push(".in");
                    std::fs::OpenOptions::new().append(true).create(true).open(p).ok()
                });
                for bytes in in_rx {
                    if let Some(f) = &mut log {
                        let _ = std::io::Write::write_all(f, &bytes);
                    }
                    let mut rest: &[u8] = &bytes;
                    while !rest.is_empty() {
                        let mut n = 0u32;
                        if unsafe { WriteFile(input.0, Some(rest), Some(&mut n), None) }.is_err() || n == 0 {
                            return;
                        }
                        rest = &rest[n as usize..];
                    }
                }
            })?;

            // exit watcher: once the child ends, close the pseudoconsole so its output pipe ends after the last bytes
            let console = spawned.console.clone();
            let p = process.clone();
            std::thread::Builder::new().name("inalterm-pty-wait".into()).spawn(move || {
                unsafe { WaitForSingleObject(p.0, INFINITE) };
                console.close();
            })?;

            let ev = Owned(unsafe { CreateEventW(None, true, false, None)? });
            let source = LocalSource { output: spawned.output, process, ev, ov: Box::default(), buf: vec![0u8; READ_SIZE], pending: false };
            let write_tx = in_tx.clone();
            let write = move |b: Cow<'static, [u8]>| {
                let _ = write_tx.send(b);
            };
            std::thread::Builder::new()
                .name("inalterm-pty-read".into())
                .spawn(move || read_loop(source, None, term, listener, tx, shared, write))?;

            Ok(Io::Local { console: spawned.console, input: in_tx })
        }

        pub fn write(&self, bytes: Cow<'static, [u8]>) {
            match self {
                Io::Local { input, .. } => {
                    let _ = input.send(bytes);
                }
                Io::Remote { out, .. } => {
                    let _ = out.send(ToHost::Input(bytes.into_owned()));
                }
            }
        }

        pub fn resize(&self, size: WindowSize) {
            match self {
                Io::Local { console, .. } => console.resize(size.num_cols, size.num_lines),
                Io::Remote { out, .. } => {
                    let _ = out.send(ToHost::Resize(size.num_cols, size.num_lines));
                }
            }
        }

        pub fn session(&self) -> Option<String> {
            match self {
                Io::Local { .. } => None,
                Io::Remote { remote, .. } => Some(remote.session_ref()),
            }
        }

        pub fn detach(&self, keep_secs: u32) -> bool {
            match self {
                Io::Local { .. } => false,
                Io::Remote { remote, detached, .. } => {
                    // straight to the pipe, not through the writer: the process may end right after
                    let ok = remote.send(ToHost::Detach(keep_secs)).is_ok();
                    detached.store(ok, Ordering::Relaxed);
                    ok
                }
            }
        }

        pub fn shutdown(&self) {
            match self {
                Io::Local { console, .. } => {
                    // closing can wait for the output to be read: not on the UI thread
                    let console = console.clone();
                    let _ = std::thread::Builder::new().name("inalterm-pty-close".into()).spawn(move || console.close());
                }
                Io::Remote { out, detached, .. } => {
                    if !detached.load(Ordering::Relaxed) {
                        let _ = out.send(ToHost::Close);
                    }
                }
            }
        }
    }

    /// Whether a chunk changed what is on screen: not when a synchronized update holds all of it, nor when all it did
    /// outside one was to start one (`CSI ? 2026 h`, which the parser does not keep in its buffer).
    pub(super) fn shows_something(len: usize, held_before: usize, held_after: usize) -> bool {
        const BSU: usize = b"\x1b[?2026h".len();
        if held_after == 0 {
            return len > 0;
        }
        // bytes the update took from this chunk (a new update may have started after one ended)
        let taken = if held_after >= held_before { held_after - held_before } else { held_after };
        len.saturating_sub(taken) > BSU
    }

    /// Writes the replies the parser asked for, in order (a DA1 answer after the colour answer before it).
    pub(super) fn send_replies(term: &Term<Listener>, shared: &Shared, write: &impl Fn(Cow<'static, [u8]>)) {
        let replies = std::mem::take(&mut *shared.replies.lock().unwrap());
        if replies.is_empty() {
            return;
        }
        let theme = *shared.theme.lock().unwrap();
        for r in replies {
            let text = match r {
                Event::PtyWrite(t) => t,
                Event::ColorRequest(index, format) => {
                    let Some(theme) = theme else { continue };
                    format(crate::colors::hsla_to_rgb(crate::colors::palette_color(index, term.colors(), &theme)))
                }
                Event::TextAreaSizeRequest(format) => {
                    let size = GridSize { cols: term.columns(), rows: term.screen_lines() };
                    format(super::window_size(size, *shared.cell_px.lock().unwrap()))
                }
                _ => continue,
            };
            write(Cow::Owned(text.into_bytes()));
        }
    }

    /// Reads the shell's output into the parser until it ends. `replay` (a window taking over a session) is parsed
    /// first, quietly: no answers to its queries, no bells, no notifications.
    fn read_loop(
        mut source: impl Source,
        replay: Option<Vec<u8>>,
        term: Arc<FairMutex<Term<Listener>>>,
        listener: Listener,
        tx: UnboundedSender<EngineEvent>,
        shared: Arc<Shared>,
        write: impl Fn(Cow<'static, [u8]>),
    ) {
        let mut parser: Processor = Processor::new();
        let mut scanner = OscScanner::new();
        // development aid: `INALTERM_PTY_LOG=<file>` appends everything ConPTY sends
        let stats = log::log_enabled!(target: "inal_term::pty", log::Level::Debug);
        let (mut st_since, mut st_bytes, mut st_reads, mut st_parse, mut st_wait) =
            (Instant::now(), 0usize, 0u32, std::time::Duration::ZERO, std::time::Duration::ZERO);
        let mut raw_log = std::env::var_os("INALTERM_PTY_LOG")
            .and_then(|p| std::fs::OpenOptions::new().append(true).create(true).open(p).ok());

        let found = |found: Found, quiet: bool| match found {
            Found::Cwd(path) => {
                let _ = tx.unbounded_send(EngineEvent::Cwd(path));
            }
            Found::Notify { title, body } => {
                if !quiet {
                    let _ = tx.unbounded_send(EngineEvent::Notify { title, body });
                }
            }
            Found::Status(r) => {
                let _ = tx.unbounded_send(EngineEvent::Status(r));
            }
            Found::Prompt => {
                let _ = tx.unbounded_send(EngineEvent::Prompt);
            }
            Found::Win32Input(on) => shared.win32_input.store(on, Ordering::Relaxed),
            // answered before the parser's replies of this chunk: a program sends these before its DA1
            Found::XtVersion => {
                if !quiet {
                    write(Cow::Owned(super::xtversion().into_bytes()));
                }
            }
            Found::StatusQuery => {
                if !quiet {
                    write(Cow::Borrowed(crate::status::QUERY_REPLY.as_bytes()));
                }
            }
        };

        if let Some(replay) = replay {
            shared.replaying.store(true, Ordering::Relaxed);
            scanner.feed(&replay, |f| found(f, true));
            let mut t = term.lock();
            parser.advance(&mut *t, &replay);
            if parser.sync_bytes_count() > 0 {
                parser.stop_sync(&mut *t);
            }
            shared.replies.lock().unwrap().clear();
            drop(t);
            shared.replaying.store(false, Ordering::Relaxed);
            listener.send_event(Event::Wakeup);
        }

        let mut chunk = Vec::with_capacity(READ_SIZE);
        loop {
            let wait = match parser.sync_timeout().sync_timeout() {
                Some(at) => at.saturating_duration_since(Instant::now()).as_millis().min(u32::MAX as u128 - 1) as u32,
                None => INFINITE,
            };
            match source.read(wait, &mut chunk) {
                Got::Data => {
                    if chunk.is_empty() {
                        continue;
                    }
                    if let Some(f) = &mut raw_log {
                        let _ = std::io::Write::write_all(f, &chunk);
                    }
                    scanner.feed(&chunk, |f| found(f, false));
                    let held_before = parser.sync_bytes_count();
                    let asked = Instant::now();
                    let mut t = term.lock();
                    let got = Instant::now();
                    parser.advance(&mut *t, &chunk);
                    send_replies(&t, &shared, &write);
                    drop(t);
                    let held = parser.sync_bytes_count();
                    if stats {
                        st_bytes += chunk.len();
                        st_reads += 1;
                        st_wait += got - asked;
                        st_parse += got.elapsed();
                        if st_since.elapsed().as_secs() >= 2 {
                            log::debug!(
                                target: "inal_term::pty",
                                "{:.1} MB in {st_reads} reads over {:.1}s: parse {:.0} ms, waiting for the lock {:.0} ms",
                                st_bytes as f64 / 1e6,
                                st_since.elapsed().as_secs_f64(),
                                st_parse.as_secs_f64() * 1000.0,
                                st_wait.as_secs_f64() * 1000.0
                            );
                            (st_since, st_bytes, st_reads, st_parse, st_wait) = (Instant::now(), 0, 0, Default::default(), Default::default());
                        }
                    }
                    if shows_something(chunk.len(), held_before, held) {
                        listener.send_event(Event::Wakeup);
                    }
                }
                Got::Timeout => {
                    let mut t = term.lock();
                    parser.stop_sync(&mut *t);
                    send_replies(&t, &shared, &write);
                    drop(t);
                    listener.send_event(Event::Wakeup);
                }
                Got::End => break,
            }
        }
        // the output ended: everything was read
        if parser.sync_bytes_count() > 0 {
            parser.stop_sync(&mut *term.lock());
        }
        if let Some(code) = source.exit_code() {
            listener.send_event(Event::ChildExit(std::process::ExitStatus::from_raw(code)));
        }
        term.lock().exit();
        listener.send_event(Event::Wakeup);
    }
}

#[cfg(not(windows))]
mod unix {
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::io::{self, Read};
    use std::sync::Arc;

    use alacritty_terminal::event::{OnResize, WindowSize};
    use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
    use alacritty_terminal::sync::FairMutex;
    use alacritty_terminal::term::Term;
    use alacritty_terminal::tty::{self, ChildEvent, EventedPty, EventedReadWrite};
    use futures::channel::mpsc::UnboundedSender;
    use polling::{Event as PollEvent, PollMode, Poller};

    use super::{EngineEvent, GridSize, Launch, Listener, window_size};
    use crate::osc::OscScanner;

    pub struct Io {
        sender: EventLoopSender,
    }

    impl Io {
        pub fn spawn(
            launch: &Launch,
            size: GridSize,
            cell_px: (u16, u16),
            term: Arc<FairMutex<Term<Listener>>>,
            listener: Listener,
            tx: UnboundedSender<EngineEvent>,
            _shared: Arc<super::Shared>,
        ) -> io::Result<Io> {
            let env: HashMap<String, String> =
                launch.env.iter().cloned().filter(|(k, _)| !k.to_ascii_uppercase().starts_with("INALTERM_")).collect();
            let options = tty::Options {
                shell: Some(tty::Shell::new(launch.program.clone(), launch.args.clone())),
                working_directory: launch.cwd.clone(),
                drain_on_exit: true,
                env,
            };
            let pty = tty::new(&options, window_size(size, cell_px), 0)?;
            let pty = TeePty { inner: TeeReader { pty, scanner: OscScanner::new(), tx } };
            let event_loop = EventLoop::new(term, listener, pty, true, false)?;
            let sender = event_loop.channel();
            event_loop.spawn();
            Ok(Io { sender })
        }

        pub fn write(&self, bytes: Cow<'static, [u8]>) {
            let _ = self.sender.send(Msg::Input(bytes));
        }

        pub fn resize(&self, size: WindowSize) {
            let _ = self.sender.send(Msg::Resize(size));
        }

        pub fn shutdown(&self) {
            let _ = self.sender.send(Msg::Shutdown);
        }

        pub fn session(&self) -> Option<String> {
            None
        }

        pub fn detach(&self, _keep_secs: u32) -> bool {
            false
        }
    }

    /// The PTY with its output read through an [`OscScanner`]: the folder reports go to the view, the bytes go on to
    /// the parser unchanged.
    struct TeePty {
        inner: TeeReader,
    }

    struct TeeReader {
        pty: tty::Pty,
        scanner: OscScanner,
        tx: UnboundedSender<EngineEvent>,
    }

    impl Read for TeeReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.pty.reader().read(buf)?;
            let tx = &self.tx;
            self.scanner.feed(&buf[..n], |found| {
                if let crate::osc::Found::Cwd(path) = found {
                    let _ = tx.unbounded_send(EngineEvent::Cwd(path));
                }
            });
            Ok(n)
        }
    }

    impl EventedReadWrite for TeePty {
        type Reader = TeeReader;
        type Writer = <tty::Pty as EventedReadWrite>::Writer;

        unsafe fn register(&mut self, poll: &Arc<Poller>, event: PollEvent, mode: PollMode) -> io::Result<()> {
            unsafe { self.inner.pty.register(poll, event, mode) }
        }

        fn reregister(&mut self, poll: &Arc<Poller>, event: PollEvent, mode: PollMode) -> io::Result<()> {
            self.inner.pty.reregister(poll, event, mode)
        }

        fn deregister(&mut self, poll: &Arc<Poller>) -> io::Result<()> {
            self.inner.pty.deregister(poll)
        }

        fn reader(&mut self) -> &mut Self::Reader {
            &mut self.inner
        }

        fn writer(&mut self) -> &mut Self::Writer {
            self.inner.pty.writer()
        }
    }

    impl EventedPty for TeePty {
        fn next_child_event(&mut self) -> Option<ChildEvent> {
            self.inner.pty.next_child_event()
        }
    }

    impl OnResize for TeePty {
        fn on_resize(&mut self, size: WindowSize) {
            self.inner.pty.on_resize(size)
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::{Engine, EngineEvent, GridSize, Launch};
    use alacritty_terminal::event::Event;
    use std::time::{Duration, Instant};

    fn grid_text(engine: &Engine, cols: usize, rows: usize) -> String {
        let term = engine.term.lock();
        let grid = term.grid();
        (0..rows)
            .map(|l| {
                let row = &grid[alacritty_terminal::index::Line(l as i32)];
                (0..cols).map(|c| row[alacritty_terminal::index::Column(c)].c).collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn cmd(env: Vec<(String, String)>) -> Launch {
        Launch {
            program: std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into()),
            args: vec![],
            cwd: Some(std::env::temp_dir()),
            env,
            scrollback: 100,
            cursor: Default::default(),
        }
    }

    /// A real shell through ConPTY: it starts, its output reaches the grid, its folder report reaches the channel.
    #[test]
    fn cmd_runs_and_reports_its_folder() {
        let launch = cmd(vec![("PROMPT".into(), "$e]9;9;$P$e\\$P$G".into())]);
        let (engine, mut rx) = Engine::spawn(&launch, GridSize { cols: 80, rows: 24 }, (8, 16), None).unwrap();
        engine.write(b"echo inal-marker\r".as_slice());
        let start = Instant::now();
        let mut cwd = None;
        let mut seen = false;
        while start.elapsed() < Duration::from_secs(10) && !(seen && cwd.is_some()) {
            while let Ok(e) = rx.try_recv() {
                if let EngineEvent::Cwd(p) = e {
                    cwd = Some(p);
                }
            }
            seen = grid_text(&engine, 80, 24).contains("inal-marker");
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(seen, "the echo reached the grid");
        let cwd = cwd.expect("the prompt reported its folder");
        assert!(cwd.is_absolute());
    }

    fn test_theme() -> inal_ui::TerminalColors {
        inal_ui::TerminalColors::for_palette(&inal_ui::look::Palette::dark(None))
    }

    fn unescape(s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut it = s.bytes().peekable();
        while let Some(b) = it.next() {
            if b != b'\\' {
                out.push(b);
                continue;
            }
            match it.next() {
                Some(b'e') => out.push(0x1b),
                Some(b'r') => out.push(b'\r'),
                Some(b'n') => out.push(b'\n'),
                Some(b'a') => out.push(7),
                Some(b'x') => {
                    let h: String = [it.next().unwrap_or(b'0'), it.next().unwrap_or(b'0')].iter().map(|&c| c as char).collect();
                    out.push(u8::from_str_radix(&h, 16).unwrap_or(b'?'));
                }
                Some(c) => out.push(c),
                None => {}
            }
        }
        out
    }

    /// Runs `PROBE_EXE` with `PROBE_ARGS` ('|'-separated) and types each `PROBE_INPUT` chunk ('|'-separated, escapes
    /// allowed), answering queries as the view does. With `INALTERM_CONPTY` and `INALTERM_PTY_LOG` set this shows
    /// what passes through a given ConPTY each way. Prints the grid at the end.
    #[test]
    #[ignore]
    fn probe() {
        let exe = std::env::var("PROBE_EXE").expect("PROBE_EXE");
        let args: Vec<String> = std::env::var("PROBE_ARGS").unwrap_or_default().split('|').filter(|a| !a.is_empty()).map(String::from).collect();
        let inputs: Vec<Vec<u8>> = std::env::var("PROBE_INPUT").unwrap_or_default().split('|').filter(|a| !a.is_empty()).map(unescape).collect();
        let launch = Launch { program: exe, args, ..cmd(vec![]) };
        let (engine, mut rx) = Engine::spawn(&launch, GridSize { cols: 100, rows: 30 }, (8, 16), Some(test_theme())).unwrap();
        let mut ended = false;
        let mut pump = |engine: &Engine, ms: u64, ended: &mut bool| {
            let until = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < until && !*ended {
                while let Ok(e) = rx.try_recv() {
                    match e {
                        EngineEvent::Term(Event::PtyWrite(t)) => engine.write(t.into_bytes()),
                        EngineEvent::Term(Event::ColorRequest(i, f)) => {
                            let c = if i == 257 { alacritty_terminal::vte::ansi::Rgb { r: 0x1e, g: 0x1e, b: 0x2e } } else { alacritty_terminal::vte::ansi::Rgb { r: 0xcd, g: 0xd6, b: 0xf4 } };
                            engine.write(f(c).into_bytes());
                        }
                        EngineEvent::Term(Event::Exit) => *ended = true,
                        _ => {}
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        pump(&engine, 1500, &mut ended);
        for i in inputs {
            engine.write(i);
            pump(&engine, 400, &mut ended);
        }
        pump(&engine, 15000, &mut ended);
        println!("{}", grid_text(&engine, 100, 30).lines().map(str::trim_end).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n"));
    }

    /// Queries a TUI sends at start get the theme's colours and sane identities, in the order asked.
    #[test]
    fn query_replies() {
        use super::{Listener, Shared, config};
        use alacritty_terminal::term::Term;
        use alacritty_terminal::vte::ansi::Processor;
        use std::sync::{Arc, Mutex};
        let theme = test_theme();
        let shared = Arc::new(Shared { theme: Mutex::new(Some(theme)), cell_px: Mutex::new((9, 18)), ..Default::default() });
        let (tx, _rx) = futures::channel::mpsc::unbounded();
        let listener = Listener(tx, Some(shared.clone()));
        let mut term = Term::new(config(100, Default::default()), &GridSize { cols: 80, rows: 24 }, listener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"\x1b]11;?\x1b\\\x1b]10;?\x07\x1b]12;?\x07\x1b[?2026$p\x1b[?u\x1b[14t\x1b[>c\x1b[c");
        let (in_tx, in_rx) = std::sync::mpsc::channel::<std::borrow::Cow<'static, [u8]>>();
        super::win::send_replies(&term, &shared, &|b| {
            let _ = in_tx.send(b);
        });
        let got: Vec<String> = in_rx.try_iter().map(|b| String::from_utf8(b.into_owned()).unwrap()).collect();
        let hex = |c: gpui_kit::Hsla| {
            let c = crate::colors::hsla_to_rgb(c);
            format!("rgb:{0:02x}{0:02x}/{1:02x}{1:02x}/{2:02x}{2:02x}", c.r, c.g, c.b)
        };
        assert_eq!(got[0], format!("\x1b]11;{}\x1b\\", hex(theme.background)), "background, terminator kept");
        assert_eq!(got[1], format!("\x1b]10;{}\x07", hex(theme.foreground)));
        assert_eq!(got[2], format!("\x1b]12;{}\x07", hex(theme.cursor)));
        assert_eq!(got[3], "\x1b[?2026;2$y", "synchronized output: supported");
        assert_eq!(got[4], "\x1b[?0u", "kitty keyboard flags");
        assert_eq!(got[5], "\x1b[4;432;720t", "text area in pixels");
        assert!(got[6].starts_with("\x1b[>0;") && got[6].ends_with(";1c"), "DA2: {:?}", got[6]);
        assert_eq!(got[7], "\x1b[?6c", "DA1 last, as asked");
        assert_eq!(super::xtversion(), format!("\x1bP>|inalterm {}\x1b\\", env!("CARGO_PKG_VERSION")));
        assert_eq!(crate::status::QUERY_REPLY, "\x1b]7501;?\x1b\\");
    }

    #[test]
    fn synchronized_updates_wake_the_view_once() {
        use super::win::shows_something;
        // "BSU + content": held, nothing to show yet
        assert!(!shows_something(100, 0, 92));
        // a chunk that only adds to the update
        assert!(!shows_something(50, 92, 142));
        // the update ended in this chunk
        assert!(shows_something(30, 142, 0));
        // plain output
        assert!(shows_something(10, 0, 0));
        // text, then an update starts
        assert!(shows_something(100, 0, 40));
    }

    /// The child ends: its last output arrives, then its exit code, then the end.
    #[test]
    fn the_exit_code_and_last_words_arrive() {
        let launch = Launch { args: vec!["/c".into(), "echo last-words & exit 7".into()], ..cmd(vec![]) };
        let (engine, mut rx) = Engine::spawn(&launch, GridSize { cols: 80, rows: 24 }, (8, 16), None).unwrap();
        let start = Instant::now();
        let (mut code, mut ended) = (None, false);
        while start.elapsed() < Duration::from_secs(10) && !ended {
            while let Ok(e) = rx.try_recv() {
                match e {
                    EngineEvent::Term(Event::ChildExit(s)) => code = s.code(),
                    EngineEvent::Term(Event::Exit) => ended = true,
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ended, "the end was reported");
        assert_eq!(code, Some(7));
        assert!(grid_text(&engine, 80, 24).contains("last-words"));
    }
}
