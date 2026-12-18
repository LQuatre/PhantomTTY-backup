//! Windows as administrator. A program running as administrator can't live in a window that isn't (Windows keeps the two
//! apart, as Windows Terminal does), so "New window as administrator" starts a second inalterm elevated: Windows asks
//! first, and its shells run in an elevated session host of their own (`inal_term::host`).

use std::path::Path;

/// Whether this inalterm runs as administrator.
pub fn elevated() -> bool {
    #[cfg(windows)]
    {
        inal_term::host::elevated()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Starts inalterm as administrator in `cwd` (the folder of the active terminal). Windows' consent prompt comes first;
/// saying no is an error here, and nothing else happens.
#[cfg(windows)]
pub fn open_elevated(cwd: Option<&Path>) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
    // the folder as an argument of its own, quoted (a trailing backslash would escape the quote: none is left)
    let params = cwd.map(|d| format!("--cwd \"{}\"", d.display().to_string().trim_end_matches('\\'))).unwrap_or_default();
    let (exe_w, params_w) = (wide(exe.as_os_str()), wide(std::ffi::OsStr::new(&params)));
    // SAFETY: every string is NUL-terminated and outlives the call
    let r = unsafe { ShellExecuteW(None, w!("runas"), PCWSTR(exe_w.as_ptr()), PCWSTR(params_w.as_ptr()), PCWSTR::null(), SW_SHOWNORMAL) };
    // values above 32 mean it started
    if r.0 as usize > 32 { Ok(()) } else { Err(format!("ShellExecute returned {}", r.0 as usize)) }
}

#[cfg(not(windows))]
pub fn open_elevated(_cwd: Option<&Path>) -> Result<(), String> {
    Err("not on this system".into())
}
