//! The native app window: the UI in the operating system's web view (WebView2 on Windows, WKWebView on macOS,
//! WebKitGTK on Linux). The window has to run on the process's main thread.

#[cfg(any(windows, target_os = "macos"))]
#[path = "desktop.rs"]
mod platform;
#[cfg(not(any(windows, target_os = "macos")))]
#[path = "linux.rs"]
mod platform;

use crate::error::{Error, Result};
use crate::{browser, util};
use futures_util::future::BoxFuture;
use reqwest::Url;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// The interface zoom range in percent (Preferences › Interface zoom).
pub const MIN_ZOOM: u32 = 50;
pub const MAX_ZOOM: u32 = 300;

const TITLE: &str = "ZawSQL";
/// Smaller screens: the window starts maximized rather than hanging off the edge.
const WIDTH: u32 = 1360;
const HEIGHT: u32 = 860;
const MIN_WIDTH: u32 = 760;
const MIN_HEIGHT: u32 = 520;

/// A dialog's answer, empty when cancelled. The request that asked waits for it, not the window.
type Answer = BoxFuture<'static, Vec<PathBuf>>;

/// What is asked of the window, from any thread; the window's own thread does it.
enum Command {
    /// The page sent a message.
    Message(String),
    Dialog(Dialog, oneshot::Sender<Answer>),
    Close,
}

enum Dialog {
    /// Extensions without the dot; none allow every file.
    Open {
        extensions: Vec<String>,
        multiple: bool,
    },
    Save {
        description: String,
        extension: String,
    },
}

/// What a platform needs to show the window.
struct Setup {
    url: String,
    page: Page,
    /// Zoom factor; 1 is 100 %.
    zoom: f64,
    /// Where the web view keeps its data.
    data_dir: PathBuf,
}

pub struct AppWindow {
    config_dir: PathBuf,
    /// Set while the window is open.
    remote: Mutex<Option<platform::Remote>>,
    /// Files chosen in a dialog, by the id the page reads them with.
    picked: Mutex<HashMap<String, PathBuf>>,
}

impl AppWindow {
    pub fn new(config_dir: PathBuf) -> Self {
        AppWindow { config_dir, remote: Mutex::default(), picked: Mutex::default() }
    }

    /// Shows the window and blocks until it's closed, by the user or because `stopping` is cancelled (File > Exit and
    /// installing an update). Returns false, having shown nothing, when the platform's web view isn't available (for
    /// example WebKitGTK missing on Linux); the caller then uses a browser window. `zoom`: the saved interface zoom in
    /// percent, so the page doesn't first paint at 100%.
    pub fn run(&self, url: &str, stopping: CancellationToken, zoom: u32) -> bool {
        if stopping.is_cancelled() {
            return true; // Ctrl+C during startup: nothing to show any more
        }
        let setup = Setup { url: url.to_string(), page: Page::new(url), zoom: zoom_factor(zoom), data_dir: self.config_dir.join("webview") };
        let result = platform::run(setup, |remote| {
            *lock(&self.remote) = Some(remote.clone());
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread().build();
                if let Ok(runtime) = runtime {
                    runtime.block_on(stopping.cancelled());
                    remote.send(Command::Close);
                }
            });
        });
        *lock(&self.remote) = None;
        result.inspect_err(|why| util::warn(format_args!("The native window is not available ({why}); using a browser window."))).is_ok()
    }

    async fn dialog(&self, dialog: Dialog) -> Result<Vec<PathBuf>> {
        let remote = lock(&self.remote).clone().ok_or_else(|| Error::api("The native window is not open."))?;
        let (reply, answer) = oneshot::channel();
        remote.send(Command::Dialog(dialog, reply));
        // No answer: the window was closed meanwhile, which cancels the dialog.
        Ok(match answer.await {
            Ok(answer) => answer.await,
            Err(_) => Vec::new(),
        })
    }

    /// Asks where to save a file: `None` when cancelled. The dialog can't suggest a file name, so a name typed without
    /// an extension gets `ext` (".sql").
    pub async fn save_dialog(&self, description: &str, ext: &str) -> Result<Option<PathBuf>> {
        let dialog = Dialog::Save { description: description.into(), extension: ext.trim_start_matches('.').into() };
        let Some(chosen) = self.dialog(dialog).await?.pop() else { return Ok(None) };
        let path = with_extension(chosen.clone(), ext);
        if path != chosen && path.exists() {
            // The dialog asked about replacing the name as typed, not this one.
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            return Err(Error::Api(format!("{name} exists already. Choose it in the dialog to replace it.")));
        }
        Ok(Some(path))
    }

    /// Lets the user choose files (`accept`: ".csv,.txt" as for an input element). The page reads each through
    /// [`AppWindow::take_picked`] by an id: it never names a path itself.
    pub async fn open_dialog(&self, accept: &str, multiple: bool) -> Result<Vec<Value>> {
        let extensions = accept.split(',').filter_map(|a| a.trim().strip_prefix('.')).map(str::to_string).collect();
        let paths = self.dialog(Dialog::Open { extensions, multiple }).await?;
        let mut picked = lock(&self.picked);
        let mut files = Vec::new();
        for path in paths {
            let Some(size) = path.metadata().ok().filter(|m| m.is_file()).map(|m| m.len()) else { continue };
            let id = util::new_id();
            files.push(json!({ "id": id, "name": path.file_name().map(|n| n.to_string_lossy()), "size": size }));
            picked.insert(id, path);
        }
        Ok(files)
    }

    /// The path of a file chosen in [`AppWindow::open_dialog`], once.
    pub fn take_picked(&self, id: &str) -> Option<PathBuf> {
        lock(&self.picked).remove(id)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Adds `ext` to a file name that has no extension.
fn with_extension(path: PathBuf, ext: &str) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if name.rsplit_once('.').is_some_and(|(_, e)| !e.is_empty()) {
        return path;
    }
    let mut path = path.into_os_string();
    path.push(ext);
    path.into()
}

/// Where file dialogs start.
fn start_folder() -> PathBuf {
    let home = util::home_dir().unwrap_or_default();
    Some(home.join("Downloads")).filter(|d| d.is_dir()).unwrap_or(home)
}

fn zoom_factor(percent: u32) -> f64 {
    f64::from(percent.clamp(MIN_ZOOM, MAX_ZOOM)) / 100.0
}

/// The page in the window, as far as the window has to know it.
struct Page {
    site: Site,
    /// The page said it handles close requests; until then (still loading, or broken) the window just closes.
    ready: bool,
    close_asked: Option<Instant>,
}

/// What the page wants the window to do.
#[derive(Debug, PartialEq)]
enum Action {
    Nothing,
    Close,
    /// The title bar follows the app's theme.
    DarkTitleBar(bool),
    /// The web view scales the whole page, grid and editors included.
    Zoom(f64),
}

impl Page {
    fn new(url: &str) -> Self {
        Page { site: Site(Url::parse(url).ok()), ready: false, close_asked: None }
    }

    /// Messages from the page: "ready" (it handles close requests), "close" (it agreed to close), "close-cancel" (the
    /// user kept the window), "theme:dark" / "theme:light", "zoom:<percent>" and "open:<url>" (a web page for the
    /// default browser, not a web view popup).
    fn on_message(&mut self, message: &str) -> Action {
        match message.split_once(':').unwrap_or((message, "")) {
            ("ready", _) => self.ready = true,
            ("close", _) => return Action::Close,
            ("close-cancel", _) => self.close_asked = None,
            ("theme", theme @ ("dark" | "light")) => return Action::DarkTitleBar(theme == "dark"),
            ("zoom", percent) => return percent.parse().map_or(Action::Nothing, |p| Action::Zoom(zoom_factor(p))),
            ("open", url) => open_in_browser(url),
            _ => {}
        }
        Action::Nothing
    }

    /// The window's close button: the web view doesn't run beforeunload, so the page is asked instead ([`ask_to_close`]).
    /// It saves its state, asks about open transactions and answers "close". Returns true when the window closes
    /// without asking: also at a second click after a few seconds, in case the page is stuck.
    fn closes_now(&mut self, now: Instant) -> bool {
        let stuck = self.close_asked.is_some_and(|asked| now.duration_since(asked) > Duration::from_secs(5));
        if !self.ready || stuck {
            return true;
        }
        self.close_asked = Some(now);
        false
    }
}

/// The only site the window shows.
#[derive(Clone)]
struct Site(Option<Url>);

impl Site {
    fn includes(&self, url: &str) -> bool {
        let Some(site) = &self.0 else { return false };
        Url::parse(url).is_ok_and(|u| u.origin() == site.origin())
    }

    /// Whether the window may go to `url`. Other web pages open in the default browser.
    fn may_show(&self, url: &str) -> bool {
        let ours = self.includes(url);
        if !ours {
            open_in_browser(url);
        }
        ours
    }

    /// Gives the page `window.external.sendMessage(text)` and `window.external.receiveMessage(callback)` before its
    /// own scripts run. `post` is a JavaScript function that hands a string to the window.
    fn bridge(&self, post: &str) -> String {
        let origin = self.0.as_ref().map(|u| u.origin().ascii_serialization()).unwrap_or_default();
        format!(
            "(() => {{
  if (window !== window.top || location.origin !== {origin}) return;
  const post = {post};
  const callbacks = [];
  const external = {{
    sendMessage: message => {{ post(String(message)); }},
    receiveMessage: callback => {{ callbacks.push(callback); }},
  }};
  Object.defineProperty(window, 'external', {{ value: external, configurable: true }});
  Object.defineProperty(window, '__zawsqlReceive', {{ value: message => callbacks.forEach(f => f(message)) }});
}})();",
            origin = json!(origin)
        )
    }
}

/// The script that asks the page to close, see [`Page::closes_now`].
fn ask_to_close() -> &'static str {
    "window.__zawsqlReceive?.('close-request')"
}

fn open_in_browser(url: &str) {
    if let Some(url) = Url::parse(url).ok().filter(|u| matches!(u.scheme(), "http" | "https")) {
        browser::open_default(url.as_str());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://127.0.0.1:5300/#token=secret";

    #[test]
    fn the_page_is_asked_before_closing_but_cannot_prevent_it() {
        let mut page = Page::new(URL);
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        assert!(page.closes_now(start)); // not loaded yet, or broken
        assert_eq!(page.on_message("ready"), Action::Nothing);
        assert!(!page.closes_now(at(1)));
        assert!(!page.closes_now(at(3))); // an impatient second click
        assert!(page.closes_now(at(9)));
        page.on_message("close-cancel");
        assert!(!page.closes_now(at(20)));
        assert_eq!(page.on_message("close"), Action::Close);
    }

    #[test]
    fn messages() {
        let mut page = Page::new(URL);
        for (message, action) in [
            ("theme:dark", Action::DarkTitleBar(true)),
            ("theme:light", Action::DarkTitleBar(false)),
            ("theme:pink", Action::Nothing),
            ("zoom:125", Action::Zoom(1.25)),
            ("zoom:5", Action::Zoom(0.5)),
            ("zoom:9999", Action::Zoom(3.0)),
            ("zoom:-1", Action::Nothing),
            ("zoom:", Action::Nothing),
            ("open:file:///etc/passwd", Action::Nothing),
            ("", Action::Nothing),
        ] {
            assert_eq!(page.on_message(message), action, "{message}");
        }
    }

    #[test]
    fn the_window_shows_the_app_only() {
        let site = Page::new(URL).site;
        for ours in ["http://127.0.0.1:5300/", "http://127.0.0.1:5300/api/x?y#z", "blob:http://127.0.0.1:5300/1-2"] {
            assert!(site.includes(ours), "{ours}");
        }
        for other in ["http://127.0.0.1:5301/", "https://127.0.0.1:5300/", "http://127.0.0.1.example.com:5300/", "about:blank", "file:///x", ""] {
            assert!(!site.includes(other), "{other}");
        }
        let bridge = site.bridge("send");
        assert!(bridge.contains(r#"location.origin !== "http://127.0.0.1:5300""#), "{bridge}");
        assert!(!bridge.contains("secret"));
    }

    #[test]
    fn saved_files_get_an_extension() {
        for (name, expected) in [("dump", "dump.sql"), ("dump.", "dump..sql"), ("dump.txt", "dump.txt"), (".hidden", ".hidden")] {
            assert_eq!(with_extension(PathBuf::from("a.b").join(name), ".sql"), PathBuf::from("a.b").join(expected));
        }
    }
}
