//! Opens the UI in a chromeless "app mode" window of a Chromium-based browser, which makes it look like a native
//! desktop window. Falls back to the default browser when none is installed.

use crate::options::AppOptions;
use crate::util;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::Command;

pub fn launch(url: &str, opts: &AppOptions) {
    let custom = opts.browser.iter().filter(|b| !b.is_empty()).map(PathBuf::from);
    for exe in custom.chain(installed()) {
        let mut command = Command::new(&exe);
        command.arg(format!("--app={url}"));
        // Snap-packaged Chromium can't write to hidden folders in $HOME, so let it use its own profile.
        if !exe.to_string_lossy().contains("/snap/") {
            let mut profile = OsString::from("--user-data-dir=");
            profile.push(opts.config_dir.join("browser"));
            command.arg(profile);
        }
        command.args(["--no-first-run", "--no-default-browser-check", "--disable-features=Translate", "--window-size=1360,860"]);
        match start(&mut command) {
            Ok(()) => return,
            Err(e) => util::warn(format_args!("Could not start {}: {e}", exe.display())),
        }
    }
    println!("No Chromium-based browser found; opening the default browser.");
    open_default(url);
}

/// Starts a program without waiting for it.
fn start(command: &mut Command) -> io::Result<()> {
    let mut child = command.spawn()?;
    std::thread::spawn(move || child.wait()); // so that no zombie process is left when it ends
    Ok(())
}

#[cfg(windows)]
fn installed() -> Vec<PathBuf> {
    const BROWSERS: [&str; 4] = [
        r"Google\Chrome\Application\chrome.exe",
        r"Microsoft\Edge\Application\msedge.exe",
        r"BraveSoftware\Brave-Browser\Application\brave.exe",
        r"Chromium\Application\chrome.exe",
    ];
    let roots = ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"].map(|v| std::env::var_os(v).filter(|r| !r.is_empty()));
    let paths = BROWSERS.iter().flat_map(|b| roots.iter().flatten().map(move |r| PathBuf::from(r).join(b)));
    paths.filter(|p| p.is_file()).collect()
}

#[cfg(target_os = "macos")]
fn installed() -> Vec<PathBuf> {
    const BROWSERS: [&str; 4] = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    ];
    BROWSERS.iter().map(PathBuf::from).filter(|p| p.is_file()).collect()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn installed() -> Vec<PathBuf> {
    const BROWSERS: [&str; 8] = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
        "microsoft-edge-stable",
        "brave-browser",
        "vivaldi",
    ];
    on_path(&std::env::var_os("PATH").unwrap_or_default(), &BROWSERS)
}

/// Where the search path has each of the programs, if it does.
#[cfg(not(any(windows, target_os = "macos")))]
fn on_path(search_path: &std::ffi::OsStr, names: &[&str]) -> Vec<PathBuf> {
    // A relative entry ("." and the like) would find a planted "google-chrome" in the current folder; the browser
    // gets a URL that gives access to the API.
    let dirs: Vec<PathBuf> = std::env::split_paths(search_path).filter(|d| d.is_absolute()).collect();
    names.iter().filter_map(|n| dirs.iter().map(|d| d.join(n)).find(|p| p.is_file())).collect()
}

/// Opens a web page in the default browser.
pub fn open_default(url: &str) {
    if let Err(e) = open(url) {
        util::warn(format_args!("Could not open a browser: {e}. Open {url} manually."));
    }
}

#[cfg(windows)]
fn open(url: &str) -> io::Result<()> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (verb, url) = (wide("open"), wide(url));
    // SAFETY: both strings are null-terminated and live through the call; the other pointers may be null.
    let result = unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), url.as_ptr(), null(), null(), SW_SHOWNORMAL) };
    if result as usize > 32 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(not(windows))]
fn open(url: &str) -> io::Result<()> {
    start(Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" }).arg(url))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn browsers_are_found_in_absolute_path_entries_only() {
        let found = on_path("usr/bin:.::/usr/bin:/bin".as_ref(), &["env", "no-such-program"]);
        assert_eq!(found, [PathBuf::from("/usr/bin/env")]);
    }
}
