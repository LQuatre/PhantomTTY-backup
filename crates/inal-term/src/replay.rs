//! What a window that attaches to a running session needs to show it as it is: the last part of its output, and the
//! terminal state that part starts from.
//!
//! The session host keeps a session's output in chunks up to a size. A chunk that falls off the front first goes
//! through a [`ModeTracker`], so the tracker always knows the state at the start of what is kept: the private modes
//! (alternate screen, mouse reporting, bracketed paste, focus events, cursor keys...), the kitty keyboard flags, the
//! scrolling region, the keypad mode, the title, the last folder report and the last status reports. On attach the
//! window gets that state as escape sequences, then the kept output, then (a resize later) the program redraws.

use std::collections::{BTreeMap, VecDeque};

/// Private modes not restored: a synchronized update is never left open in a replay.
const SKIP_MODES: [u16; 1] = [2026];
/// The most status reports and parameters kept (anything past them is ignored, not grown without bound).
const MAX_STATUS: usize = 32;
const MAX_PARAMS: usize = 32;
const MAX_OSC: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Esc,
    Csi,
    Osc,
    OscEsc,
    /// A DCS, APC, PM or SOS string: skipped up to its ST.
    Str,
    StrEsc,
}

/// The terminal state an output stream leaves behind, as far as a replay needs it.
#[derive(Clone, Debug)]
pub struct ModeTracker {
    state: State,
    buf: Vec<u8>,
    overflow: bool,
    /// DEC private modes by number: set or reset.
    modes: BTreeMap<u16, bool>,
    /// Kitty keyboard flags: the flags under every push (`base`), then the pushed levels.
    kitty_base: u16,
    kitty: Vec<u16>,
    /// `CSI top ; bottom r`, when one is set.
    region: Option<(u16, u16)>,
    /// `ESC =` (application keypad).
    keypad: bool,
    title: Option<String>,
    cwd: Option<String>,
    /// OSC 7501 reports, the last one per id, in the order they came.
    status: Vec<(String, String)>,
}

impl Default for ModeTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ModeTracker {
    pub fn new() -> Self {
        Self {
            state: State::Ground,
            buf: Vec::new(),
            overflow: false,
            modes: BTreeMap::new(),
            kitty_base: 0,
            kitty: Vec::new(),
            region: None,
            keypad: false,
            title: None,
            cwd: None,
            status: Vec::new(),
        }
    }

    /// Whether the last byte fed ended outside any escape sequence.
    pub fn at_ground(&self) -> bool {
        self.state == State::Ground
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.step(b);
        }
    }

    /// How many bytes of `bytes` belong to a sequence already started (so a replay starting there skips them).
    pub fn rest_of_sequence(&self, bytes: &[u8]) -> usize {
        if self.at_ground() {
            return 0;
        }
        let mut probe = Scan { state: self.state };
        bytes.iter().position(|&b| probe.step(b)).map_or(bytes.len(), |i| i + 1)
    }

    fn step(&mut self, b: u8) {
        match self.state {
            State::Ground => {
                if b == 0x1b {
                    self.state = State::Esc;
                }
            }
            State::Esc => match b {
                b'[' => self.start(State::Csi),
                b']' => self.start(State::Osc),
                b'P' | b'X' | b'^' | b'_' => self.state = State::Str,
                b'=' => {
                    self.keypad = true;
                    self.state = State::Ground;
                }
                b'>' => {
                    self.keypad = false;
                    self.state = State::Ground;
                }
                b'c' => {
                    // RIS: everything back to the start
                    *self = Self::new();
                }
                0x1b => {}
                _ => self.state = State::Ground,
            },
            State::Csi => match b {
                0x20..=0x3f => self.push(b, 64),
                0x40..=0x7e => {
                    self.state = State::Ground;
                    if !self.overflow {
                        let params = std::mem::take(&mut self.buf);
                        self.csi(&params, b);
                    }
                }
                0x1b => self.state = State::Esc,
                0x18 | 0x1a => self.state = State::Ground,
                _ => {}
            },
            State::Osc => match b {
                0x07 => self.end_osc(),
                0x1b => self.state = State::OscEsc,
                0x18 | 0x1a => self.state = State::Ground,
                _ => self.push(b, MAX_OSC),
            },
            State::OscEsc => match b {
                b'\\' => self.end_osc(),
                b'[' => self.start(State::Csi),
                b']' => self.start(State::Osc),
                _ => self.state = State::Ground,
            },
            State::Str => match b {
                0x1b => self.state = State::StrEsc,
                0x07 | 0x18 | 0x1a => self.state = State::Ground,
                _ => {}
            },
            State::StrEsc => self.state = if b == b'\\' { State::Ground } else { State::Str },
        }
    }

    fn start(&mut self, state: State) {
        self.state = state;
        self.buf.clear();
        self.overflow = false;
    }

    fn push(&mut self, b: u8, max: usize) {
        if self.buf.len() < max {
            self.buf.push(b);
        } else {
            self.overflow = true;
        }
    }

    fn csi(&mut self, params: &[u8], fin: u8) {
        let (prefix, rest) = match params.first() {
            Some(p @ (b'?' | b'>' | b'<' | b'=')) => (Some(*p), &params[1..]),
            _ => (None, params),
        };
        // only plain numbers and ';' (a CSI with intermediates, like DECRQM's '$', is something else)
        if !rest.iter().all(|b| b.is_ascii_digit() || *b == b';') {
            return;
        }
        let nums: Vec<u16> = rest
            .split(|&b| b == b';')
            .take(MAX_PARAMS)
            .map(|p| std::str::from_utf8(p).ok().and_then(|s| s.parse().ok()).unwrap_or(0))
            .collect();
        let first = nums.first().copied().unwrap_or(0);
        match (prefix, fin) {
            (Some(b'?'), b'h' | b'l') => {
                for &m in nums.iter().filter(|&&m| m != 0) {
                    self.modes.insert(m, fin == b'h');
                }
            }
            (Some(b'>'), b'u') => {
                if self.kitty.len() < MAX_PARAMS {
                    self.kitty.push(first);
                }
            }
            (Some(b'<'), b'u') => {
                let n = (first.max(1) as usize).min(self.kitty.len());
                self.kitty.truncate(self.kitty.len() - n);
            }
            (Some(b'='), b'u') => {
                let mode = nums.get(1).copied().unwrap_or(1);
                let top = self.kitty.last_mut().unwrap_or(&mut self.kitty_base);
                *top = match mode {
                    2 => *top | first,
                    3 => *top & !first,
                    _ => first,
                };
            }
            (None, b'r') => {
                let bottom = nums.get(1).copied().unwrap_or(0);
                self.region = (first > 0 && bottom > first).then_some((first, bottom));
            }
            _ => {}
        }
    }

    fn end_osc(&mut self) {
        self.state = State::Ground;
        if self.overflow {
            return;
        }
        let Ok(text) = std::str::from_utf8(&self.buf) else { return };
        let text = text.to_string();
        if let Some(t) = text.strip_prefix("0;").or_else(|| text.strip_prefix("2;")) {
            self.title = Some(t.to_string());
        } else if text.starts_with("7;") || text.starts_with("9;9;") || text.starts_with("1337;CurrentDir=") {
            self.cwd = Some(text);
        } else if let Some(body) = text.strip_prefix("7501;") {
            if body.trim() == "?" {
                return;
            }
            let id = body.split(':').find_map(|kv| kv.trim().strip_prefix("id=")).unwrap_or("").trim().to_string();
            let clear = body.split(':').any(|kv| kv.trim() == "state=clear");
            if clear && id.is_empty() {
                self.status.clear();
                return;
            }
            self.status.retain(|(i, _)| *i != id);
            if !clear && self.status.len() < MAX_STATUS {
                self.status.push((id, text));
            }
        }
    }

    /// The state as escape sequences that set it up on a fresh terminal.
    pub fn restore(&self) -> Vec<u8> {
        let mut out = String::new();
        if self.keypad {
            out.push_str("\x1b=");
        }
        // the alternate screen first: switching to it clears it, and the other modes then apply on it
        for alt in [1049u16, 1047, 47] {
            if self.modes.get(&alt) == Some(&true) {
                out.push_str(&format!("\x1b[?{alt}h"));
            }
        }
        for (&m, &on) in &self.modes {
            if SKIP_MODES.contains(&m) || matches!(m, 1049 | 1047 | 47) {
                continue;
            }
            out.push_str(&format!("\x1b[?{m}{}", if on { 'h' } else { 'l' }));
        }
        if let Some((top, bottom)) = self.region {
            out.push_str(&format!("\x1b[{top};{bottom}r"));
        }
        if self.kitty_base != 0 {
            out.push_str(&format!("\x1b[={};1u", self.kitty_base));
        }
        for f in &self.kitty {
            out.push_str(&format!("\x1b[>{f}u"));
        }
        if let Some(t) = &self.title {
            out.push_str(&format!("\x1b]2;{t}\x1b\\"));
        }
        if let Some(c) = &self.cwd {
            out.push_str(&format!("\x1b]{c}\x1b\\"));
        }
        for (_, s) in &self.status {
            out.push_str(&format!("\x1b]{s}\x1b\\"));
        }
        out.into_bytes()
    }
}

/// Just the sequence boundaries, for finding where a cut sequence ends.
struct Scan {
    state: State,
}

impl Scan {
    /// Steps over `b`; true once back outside any sequence.
    fn step(&mut self, b: u8) -> bool {
        self.state = match (self.state, b) {
            (State::Esc, b'[') => State::Csi,
            (State::Esc, b']') => State::Osc,
            (State::Esc, b'P' | b'X' | b'^' | b'_') => State::Str,
            (State::Esc, 0x1b) => State::Esc,
            (State::Esc, _) => State::Ground,
            (State::Csi, 0x40..=0x7e | 0x18 | 0x1a) => State::Ground,
            (State::Csi, 0x1b) => State::Esc,
            (State::Csi, _) => State::Csi,
            (State::Osc, 0x07 | 0x18 | 0x1a) => State::Ground,
            (State::Osc, 0x1b) => State::OscEsc,
            (State::Osc, _) => State::Osc,
            (State::OscEsc, b'\\') => State::Ground,
            (State::OscEsc, b'[') => State::Csi,
            (State::OscEsc, b']') => State::Osc,
            (State::OscEsc, _) => State::Ground,
            (State::Str, 0x1b) => State::StrEsc,
            (State::Str, 0x07 | 0x18 | 0x1a) => State::Ground,
            (State::Str, _) => State::Str,
            (State::StrEsc, b'\\') => State::Ground,
            (State::StrEsc, _) => State::Str,
            (State::Ground, _) => State::Ground,
        };
        self.state == State::Ground
    }
}

/// A session's recent output and the state it starts from.
pub struct Replay {
    chunks: VecDeque<Vec<u8>>,
    len: usize,
    max: usize,
    base: ModeTracker,
}

impl Replay {
    /// Keeps about `max` bytes (at least the last chunk, whatever its size).
    pub fn new(max: usize) -> Self {
        Self { chunks: VecDeque::new(), len: 0, max, base: ModeTracker::new() }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.chunks.push_back(chunk.to_vec());
        self.len += chunk.len();
        while self.len > self.max && self.chunks.len() > 1 {
            let old = self.chunks.pop_front().expect("more than one chunk");
            self.len -= old.len();
            self.base.feed(&old);
        }
    }

    /// What an attaching window replays: the state at the start of the kept output, then the output (from the first
    /// byte past any sequence the cut fell inside).
    pub fn snapshot(&self) -> Vec<u8> {
        let mut out = self.base.restore();
        out.reserve(self.len);
        let mut skip = self.chunks.front().map_or(0, |c| self.base.rest_of_sequence(c));
        for c in &self.chunks {
            let from = skip.min(c.len());
            skip -= from;
            out.extend_from_slice(&c[from..]);
        }
        out
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restored(bytes: &[u8]) -> String {
        let mut t = ModeTracker::new();
        t.feed(bytes);
        String::from_utf8(t.restore()).unwrap()
    }

    #[test]
    fn modes_and_the_alternate_screen() {
        let r = restored(b"\x1b[?1049h\x1b[?1000;1006h\x1b[?2004h\x1b[?25l\x1b[?2026h\x1b[?1000l");
        assert!(r.starts_with("\x1b[?1049h"), "alternate screen first: {r:?}");
        assert!(r.contains("\x1b[?1000l") && r.contains("\x1b[?1006h") && r.contains("\x1b[?2004h") && r.contains("\x1b[?25l"));
        assert!(!r.contains("2026"), "never a synchronized update left open");
        assert!(!restored(b"\x1b[?1049h\x1b[?1049l").contains("1049"), "left the alternate screen: nothing to restore");
    }

    #[test]
    fn kitty_flags_push_pop_and_set() {
        assert_eq!(restored(b"\x1b[>1u\x1b[>31u\x1b[<u"), "\x1b[>1u");
        assert_eq!(restored(b"\x1b[>1u\x1b[=2;2u"), "\x1b[>3u");
        assert_eq!(restored(b"\x1b[=5u"), "\x1b[=5;1u");
        assert_eq!(restored(b"\x1b[>1u\x1b[>2u\x1b[<5u"), "");
    }

    #[test]
    fn titles_folders_and_status() {
        let r = restored(b"\x1b]0;one\x07\x1b]2;two\x1b\\\x1b]9;9;C:\\x\x07\x1b]7501;state=working:id=a\x07\x1b]7501;state=blocked:id=b\x07\x1b]7501;state=done:id=a\x07");
        assert!(r.contains("\x1b]2;two\x1b\\"));
        assert!(r.contains("\x1b]9;9;C:\\x\x1b\\"));
        let b = r.find("state=blocked").unwrap();
        let a = r.find("state=done:id=a").unwrap();
        assert!(b < a && !r.contains("state=working"), "the last report per id, in order: {r:?}");
        assert!(!restored(b"\x1b]7501;state=working\x07\x1b]7501;state=clear\x07").contains("7501"));
    }

    #[test]
    fn region_keypad_and_reset() {
        assert_eq!(restored(b"\x1b=\x1b[2;20r"), "\x1b=\x1b[2;20r");
        assert_eq!(restored(b"\x1b[2;20r\x1b[r"), "");
        assert_eq!(restored(b"\x1b[?1049h\x1b[>1u\x1bc"), "", "RIS resets everything");
        // DECRQM and other CSIs with intermediates change nothing
        assert_eq!(restored(b"\x1b[?2026$p\x1b[>0q\x1b[6n"), "");
    }

    #[test]
    fn strings_are_skipped() {
        assert_eq!(restored(b"\x1bP>|x\x1b[?1049h\x1b\\\x1b]2;t\x07"), "\x1b]2;t\x1b\\");
    }

    #[test]
    fn the_replay_starts_from_the_state_its_output_starts_from() {
        let mut r = Replay::new(10);
        r.push(b"\x1b[?1049h");
        r.push(b"\x1b[?2004h");
        r.push(b"0123456789");
        // the first two chunks fell off: their modes come first, then what is kept
        let s = String::from_utf8(r.snapshot()).unwrap();
        assert_eq!(s, "\x1b[?1049h\x1b[?2004h0123456789");
        assert_eq!(r.len(), 10);
    }

    #[test]
    fn a_cut_sequence_is_not_replayed_as_text() {
        let mut r = Replay::new(4);
        r.push(b"ab\x1b[3");
        r.push(b"1mred");
        let s = String::from_utf8(r.snapshot()).unwrap();
        assert_eq!(s, "red", "the tail of the cut CSI is skipped: {s:?}");
    }

    #[test]
    fn one_big_chunk_is_kept_whole() {
        let mut r = Replay::new(4);
        r.push(b"0123456789");
        assert_eq!(r.snapshot(), b"0123456789");
    }
}
