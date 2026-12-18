//! Restarting inalterm without ending what runs in it (an update, or "Restart inalterm" in the palette).
//!
//! Every terminal lets go of its session in the session host (`inal_term::host`), which keeps it a while; every window
//! writes where it is and what it shows to `handoff.toml`; then inalterm restarts (through Velopack when an update is
//! applied). The next start finds the file, opens the same windows and takes the sessions over: a program that was
//! running, Claude Code included, never noticed.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::{AnyWindowHandle, App, Global, WeakEntity};
use serde::{Deserialize, Serialize};

use crate::app::Workspace;
use crate::state::SavedWindow;

/// How long a detached session waits for the next start (an update unpacks in that time).
pub const KEEP_SECS: u32 = 180;
/// A file older than this is from a restart that never happened.
const STALE: Duration = Duration::from_secs(KEEP_SECS as u64);

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Handoff {
    /// Unix seconds when it was written.
    pub at: u64,
    pub windows: Vec<HandoffWindow>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HandoffWindow {
    pub window: Option<SavedWindow>,
    pub layout: inal_panes::SerializedLayout,
}

/// The open windows' workspaces, for a restart to reach every one.
#[derive(Default)]
pub struct Workspaces(pub Vec<(AnyWindowHandle, WeakEntity<Workspace>)>);

impl Global for Workspaces {}

pub fn register(window: AnyWindowHandle, ws: WeakEntity<Workspace>, cx: &mut App) {
    let list = &mut cx.default_global::<Workspaces>().0;
    list.retain(|(_, w)| w.upgrade().is_some());
    list.push((window, ws));
}

fn path() -> std::path::PathBuf {
    inal_ui::paths::data_dir().join("handoff.toml")
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The windows a restart left for this start, once (the file goes as it is read).
pub fn take() -> Option<Handoff> {
    let p = path();
    let text = std::fs::read_to_string(&p).ok()?;
    let _ = std::fs::remove_file(&p);
    let h: Handoff = toml::from_str(&text).ok()?;
    (now().saturating_sub(h.at) <= STALE.as_secs() && !h.windows.is_empty()).then_some(h)
}

/// Restarts inalterm, keeping every running program. With `update`, the downloaded update is applied on the way.
pub fn restart(update: bool, cx: &mut App) {
    let list = cx.default_global::<Workspaces>().0.clone();
    let mut windows = Vec::new();
    for (handle, ws) in list {
        let Some(ws) = ws.upgrade() else { continue };
        if let Err(e) = handle.update(cx, |_, window, cx| {
            ws.update(cx, |ws, cx| windows.push(ws.hand_off(window, cx)));
        }) {
            log::warn!("handing a window over: {e}");
        }
    }
    let text = toml::to_string_pretty(&Handoff { at: now(), windows }).unwrap_or_default();
    if let Err(e) = inal_ui::paths::write_atomic(&path(), text.as_bytes()) {
        log::warn!("handoff.toml: {e}");
    }
    let relaunched = if update {
        crate::update::apply_when_closed().inspect_err(|e| log::warn!("applying the update: {e}")).is_ok()
    } else {
        false
    };
    if !relaunched && let Err(e) = start_again() {
        log::warn!("starting inalterm again: {e}");
    }
    cx.quit();
}

/// Starts inalterm again, on its own (not a child of this process, which is about to end): a newer add-on copy next to
/// this one when rustyfiles installed one, else this exe.
fn start_again() -> std::io::Result<()> {
    let exe = match crate::update::newer_sibling() {
        Some((_, exe)) => exe,
        None => std::env::current_exe()?,
    };
    let mut cmd = std::process::Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        if cmd.creation_flags(DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB).spawn().is_ok() {
            return Ok(());
        }
        cmd.creation_flags(DETACHED_PROCESS);
    }
    cmd.spawn().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_staleness() {
        let h = Handoff { at: now(), windows: vec![] };
        let text = toml::to_string_pretty(&h).unwrap();
        let back: Handoff = toml::from_str(&text).unwrap();
        assert_eq!(back.at, h.at);
        assert!(now().saturating_sub(back.at) <= STALE.as_secs());
    }
}
