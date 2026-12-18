//! Updates for the copy installed with `inalterm-win-Setup.exe` (Velopack, from this repository's GitHub releases).
//!
//! The copy rustyfiles installs as an add-on is not a Velopack install: rustyfiles updates it, each version in a folder
//! of its own (`…\inalterm\<version>\inalterm.exe`). A newer folder next to this one is an update waiting too: the
//! window offers a restart into it (see [`newer_sibling`]). The zip run from any folder updates neither way.
//!
//! HOW AN UPDATE ARRIVES. A while after the start, and then twice a day, a thread asks GitHub for a newer release and
//! downloads it. It is applied at the next start of inalterm, before any window opens; Velopack then starts the new
//! version in its place. Nothing is applied while inalterm runs: Velopack stops every process in the install folder to
//! swap the files, and those are the user's shells. For the same reason the start only applies it when no other inalterm
//! is running (a named mutex, held for the life of the process).

use std::time::Duration;

use velopack::sources::{FileSource, GithubSource};
use velopack::{UpdateCheck, UpdateManager, VelopackApp};

const REPO: &str = "https://github.com/LQuatre/PhantomTTY";
/// The first check waits until the window is up and the shell has started.
const FIRST_CHECK: Duration = Duration::from_secs(30);
const EVERY: Duration = Duration::from_secs(12 * 60 * 60);

/// Velopack's install, update and uninstall hooks (they return quickly and exit), and a downloaded update applied when
/// this is the only inalterm running. The first thing `main` does.
pub fn startup() {
    let alone = only_inalterm_running();
    VelopackApp::build().set_auto_apply_on_startup(alone).run();
}

/// Looks for a newer version now and then, and downloads it for the next start. Does nothing outside a Velopack install.
pub fn check_in_background() {
    std::thread::Builder::new()
        .name("updates".into())
        .spawn(|| {
            let Some(um) = manager() else {
                // an add-on copy: rustyfiles puts a newer version next to this one
                if newer_sibling().is_none() && !in_version_folder() {
                    return;
                }
                std::thread::sleep(FIRST_CHECK);
                loop {
                    *SIBLING.lock().unwrap() = newer_sibling().map(|(v, _)| v);
                    std::thread::sleep(SIBLING_EVERY);
                }
            };
            std::thread::sleep(FIRST_CHECK);
            loop {
                match um.check_for_updates() {
                    Ok(UpdateCheck::UpdateAvailable(info)) => match um.download_updates(&info, None) {
                        Ok(()) => log::info!("inalterm {} is downloaded; it is applied at the next start", info.TargetFullRelease.Version),
                        Err(e) => log::warn!("update download: {e}"),
                    },
                    Ok(_) => {}
                    Err(e) => log::warn!("update check: {e}"),
                }
                // downloaded now or by an earlier run that could not apply it: the window offers a restart
                *PENDING.lock().unwrap() = um.get_update_pending_restart();
                std::thread::sleep(EVERY);
            }
        })
        .ok();
}

/// A downloaded update waiting to be applied.
static PENDING: std::sync::Mutex<Option<velopack::VelopackAsset>> = std::sync::Mutex::new(None);

/// A newer add-on copy found next to this one, by its version.
static SIBLING: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
/// How often an add-on copy looks for a newer one next to it (a look is one small folder listing).
const SIBLING_EVERY: Duration = Duration::from_secs(5 * 60);

/// The version of an update waiting to be started: downloaded (Velopack), or installed next to this copy (rustyfiles).
pub fn pending_version() -> Option<String> {
    PENDING.lock().unwrap().as_ref().map(|a| a.Version.clone()).or_else(|| SIBLING.lock().unwrap().clone())
}

/// A version folder's name as numbers, and whether it is a pre-release or local build ("0.1.4-local.2" is before
/// "0.1.4"). `None` for a name that is no version.
fn version_key(name: &str) -> Option<(Vec<u64>, bool, Vec<u64>)> {
    let (main, pre) = match name.split_once('-') {
        Some((m, p)) => (m, Some(p)),
        None => (name, None),
    };
    let nums: Option<Vec<u64>> = main.split('.').map(|p| p.parse().ok()).collect();
    let nums = nums.filter(|n| (2..=4).contains(&n.len()))?;
    let pre_nums: Vec<u64> = pre.map(|p| p.split(|c: char| !c.is_ascii_digit()).filter_map(|x| x.parse().ok()).collect()).unwrap_or_default();
    // a release sorts after its pre-releases: (numbers, is release, pre-release numbers)
    Some((nums, pre.is_none(), pre_nums))
}

fn in_version_folder() -> bool {
    let exe = std::env::current_exe().ok();
    exe.as_ref().and_then(|e| e.parent()).and_then(|d| d.file_name()).and_then(|n| n.to_str()).is_some_and(|n| version_key(n).is_some())
}

/// A newer inalterm installed next to this one (`<root>\<version>\inalterm.exe`, as rustyfiles' add-ons are): its
/// version and exe. Only when this copy runs from such a version folder itself.
pub fn newer_sibling() -> Option<(String, std::path::PathBuf)> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let mine = version_key(dir.file_name()?.to_str()?)?;
    let name = exe.file_name()?.to_owned();
    std::fs::read_dir(dir.parent()?)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let v = e.file_name().to_str()?.to_string();
            let key = version_key(&v)?;
            let exe = e.path().join(&name);
            (key > mine && exe.is_file()).then_some((key, v, exe))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, v, exe)| (v, exe))
}

/// Asks Velopack to apply the downloaded update once this process has ended, and start inalterm again after it
/// (the session host is not in the install folder: its shells keep running through the update).
pub fn apply_when_closed() -> Result<(), String> {
    let asset = PENDING.lock().unwrap().clone().ok_or("no update is waiting")?;
    let um = manager().ok_or("not an installed copy")?;
    um.wait_exit_then_apply_updates(&asset, true, true, Vec::<String>::new()).map_err(|e| e.to_string())
}

/// The Velopack install this copy belongs to. `INALTERM_UPDATE_FEED` names a local folder of packed releases to update
/// from instead of GitHub (for trying an update before it is released).
fn manager() -> Option<UpdateManager> {
    let made = match std::env::var_os("INALTERM_UPDATE_FEED") {
        Some(dir) => UpdateManager::new(FileSource::new(dir), None, None),
        None => UpdateManager::new(GithubSource::new(REPO, None, false), None, None),
    };
    made.ok()
}

/// Whether no other inalterm is running (any copy: they share the mutex). Also takes the mutex for this process.
#[cfg(windows)]
fn only_inalterm_running() -> bool {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::core::w;
    // SAFETY: a named mutex with default security; the handle is kept open until the process ends
    match unsafe { CreateMutexW(None, false, w!("Local\\phantom.running")) } {
        Ok(_handle) => (unsafe { GetLastError() }) != ERROR_ALREADY_EXISTS,
        Err(_) => false,
    }
}

#[cfg(not(windows))]
fn only_inalterm_running() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::version_key;

    #[test]
    fn versions_sort_as_releases_do() {
        let k = |s| version_key(s).unwrap();
        assert!(k("0.1.5") > k("0.1.4"));
        assert!(k("0.1.10") > k("0.1.9"));
        assert!(k("0.1.4") > k("0.1.4-local.2"));
        assert!(k("0.1.4-local.3") > k("0.1.4-local.2"));
        assert!(k("0.1.5-local.1") > k("0.1.4"));
        assert!(version_key("debug").is_none());
        assert!(version_key("current").is_none());
        assert!(version_key("1").is_none());
    }
}
