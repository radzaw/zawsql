//! Self-update from GitHub Releases: finds the latest release, downloads the executable for this platform
//! (zawsql-<platform>[.exe]) next to the running one, checks it against the release's SHA256SUMS, swaps it in and
//! restarts on the same port and token so the open window just reloads.
//!
//! Released versions update themselves by what is agreed here: the asset names, the checksum file, the command lines
//! of the helper mode and of the restarted app, the token variable and the file names must stay as they are.

use crate::authenticode::{self, Publisher};
use crate::error::{Error, Result};
use crate::options::{AppOptions, TOKEN_VARIABLE};
use crate::util;
use regex::Regex;
use reqwest::{StatusCode, Url};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{self, AtomicBool};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const DEFAULT_SOURCE: &str = "https://api.github.com/repos/radzaw/zawsql/releases/latest";
/// Downloads take long, so they have no time limit as a whole: they end when no data arrives for this long.
const STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// The release this is: the version of its tag when built for a release, else the one of the source code.
const VERSION: &str = match option_env!("ZAWSQL_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};

/// The platform as the names of the release files have it.
pub const PLATFORM: &str = match (std::env::consts::OS.as_bytes(), std::env::consts::ARCH.as_bytes()) {
    (b"windows", b"x86_64") => "win-x64",
    (b"windows", b"aarch64") => "win-arm64",
    (b"macos", b"x86_64") => "osx-x64",
    (b"macos", b"aarch64") => "osx-arm64",
    (b"linux", b"x86_64") => "linux-x64",
    (b"linux", b"aarch64") => "linux-arm64",
    _ => "other",
};

/// The running version without build metadata ("+…").
pub fn current_version() -> &'static str {
    VERSION.split('+').next().unwrap_or(VERSION)
}

/// Release API URL; ZAWSQL_UPDATE_URL overrides it (tests, mirrors).
fn source() -> String {
    overridden_source().unwrap_or_else(|| DEFAULT_SOURCE.into())
}

fn overridden_source() -> Option<String> {
    std::env::var("ZAWSQL_UPDATE_URL").ok().filter(|u| !u.is_empty())
}

/// The release list next to the source ("…/releases/latest" → "…/releases"); none for other feeds.
fn list_source(source: &str) -> Option<String> {
    source.strip_suffix("/latest").filter(|s| s.ends_with("/releases")).map(|s| format!("{s}?per_page=50"))
}

pub fn asset_name(platform: &str) -> String {
    format!("zawsql-{platform}{}", if platform.starts_with("win") { ".exe" } else { "" })
}

/// The running executable. Determined at the start: an update by another process moves it aside later.
fn exe_path() -> Option<&'static Path> {
    static EXE: LazyLock<Option<PathBuf>> = LazyLock::new(|| std::env::current_exe().ok());
    EXE.as_deref()
}

/// Who signed this running copy (Windows only); the file can't change while it runs, so checked once.
fn own_signer() -> Option<&'static Publisher> {
    static SIGNER: LazyLock<Option<Publisher>> = LazyLock::new(|| authenticode::signer_of(exe_path()?));
    SIGNER.as_ref()
}

// ---------------------------------------------------------------- versions and releases

/// Compares versions like 1.2.3, v1.10.0, 2.0.0-beta.1 (a pre-release sorts before its release).
fn compare_versions(a: &str, b: &str) -> Ordering {
    static FORMAT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^v?([0-9]+)(?:\.([0-9]+))?(?:\.([0-9]+))?(?:\.([0-9]+))?(?:-([0-9A-Za-z.-]+))?").unwrap());
    let (Some(x), Some(y)) = (FORMAT.captures(a.trim()), FORMAT.captures(b.trim())) else { return a.cmp(b) };
    let numbers = |c: &regex::Captures| [1, 2, 3, 4].map(|i| c.get(i).map_or(0, |n| n.as_str().parse().unwrap_or(u64::MAX)));
    numbers(&x).cmp(&numbers(&y)).then_with(|| match (x.get(5), y.get(5)) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(p), Some(q)) => compare_pre_releases(p.as_str(), q.as_str()),
    })
}

/// Semantic versioning order: dot-separated parts, numbers numerically (beta.10 after beta.9) and before words.
fn compare_pre_releases(a: &str, b: &str) -> Ordering {
    fn part(s: &str) -> (bool, u64, &str) {
        s.parse().map_or((true, 0, s), |n| (false, n, ""))
    }
    a.split('.').map(part).cmp(b.split('.').map(part))
}

/// "<sha256>  <file>" lines (sha256sum format, also with "*" for binary mode) → file → lower-case hash.
fn parse_checksums(text: &str) -> HashMap<String, String> {
    let parse = |line: &str| {
        let (hash, file) = line.trim().split_once(char::is_whitespace)?;
        let file = file.trim_start();
        let file = file.strip_prefix('*').unwrap_or(file).trim();
        let valid = hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_hexdigit()) && !file.is_empty();
        valid.then(|| (file.to_string(), hash.to_ascii_lowercase()))
    };
    text.lines().filter_map(parse).collect()
}

#[derive(Debug, Clone, Serialize)]
struct Asset {
    name: String,
    #[serde(skip)]
    url: String,
    size: u64,
}

#[derive(Debug, Clone)]
struct Release {
    version: String,
    name: Option<String>,
    notes: Option<String>,
    page: Option<String>,
    published: Option<String>,
    assets: Vec<Asset>,
}

impl Release {
    /// Reads a release of the GitHub API; `None` when it isn't one.
    fn parse(r: &Value) -> Option<Release> {
        let text = |v: &Value| v.as_str().map(str::to_string);
        let asset =
            |a: &Value| Some(Asset { name: text(&a["name"])?, url: text(&a["browser_download_url"])?, size: a["size"].as_u64().unwrap_or_default() });
        Some(Release {
            version: r["tag_name"].as_str()?.trim_start_matches(['v', 'V']).to_string(),
            name: text(&r["name"]),
            notes: text(&r["body"]),
            page: text(&r["html_url"]),
            published: text(&r["published_at"]),
            assets: r["assets"].as_array().into_iter().flatten().filter_map(asset).collect(),
        })
    }

    fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }
}

// ---------------------------------------------------------------- downloading

fn http_client() -> reqwest::Client {
    let redirects = reqwest::redirect::Policy::custom(|next| {
        let secure = next.previous().last().is_some_and(|u| u.scheme() == "https");
        if secure && next.url().scheme() != "https" {
            next.error("redirected to an insecure connection")
        } else if next.previous().len() > 20 {
            next.error("too many redirects")
        } else {
            next.follow()
        }
    });
    let accept = reqwest::header::HeaderValue::from_static("application/vnd.github+json");
    reqwest::Client::builder()
        .user_agent(format!("ZawSQL/{}", current_version()))
        .default_headers([(reqwest::header::ACCEPT, accept)].into_iter().collect())
        .connect_timeout(Duration::from_secs(30))
        .redirect(redirects)
        .build()
        .unwrap_or_default()
}

/// What went wrong, without the URL and the layers around it.
fn http_error(e: reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = &e;
    while let Some(inner) = cause.source() {
        cause = inner;
    }
    cause.to_string()
}

fn status_error(status: StatusCode) -> String {
    format!("Response status code does not indicate success: {} ({}).", status.as_u16(), status.canonical_reason().unwrap_or_default())
}

/// Releases are fetched over HTTPS. Plain HTTP only from this machine, or from an explicitly configured update
/// source (ZAWSQL_UPDATE_URL, for tests and private mirrors).
fn check_url(url: &str) -> Result<Url> {
    let u = Url::parse(url).map_err(|e| Error::Api(format!("Invalid download address {url}: {e}")))?;
    let host = u.host_str().unwrap_or_default().trim_matches(['[', ']']);
    let local = host == "localhost" || host.parse::<IpAddr>().is_ok_and(|a| a.is_loopback());
    if u.scheme() == "https" || (u.scheme() == "http" && (local || overridden_source().is_some())) {
        return Ok(u);
    }
    Err(Error::Api(format!("Refusing to download over an insecure connection: {url}")))
}

/// Downloads `asset_url` to `target` and checks it against the SHA-256 that `sums_url` (a sha256sum file) lists for
/// `asset_name`. On any failure the partial file is removed and the error explains why. `progress` gets the total
/// size, if known, and the bytes received so far.
pub async fn download_verified(
    http: &reqwest::Client,
    asset_url: &str,
    sums_url: &str,
    asset_name: &str,
    target: &Path,
    progress: impl FnMut(Option<u64>, u64),
) -> Result<()> {
    let result = download(http, asset_url, sums_url, asset_name, target, progress).await;
    if result.is_err() {
        let _ = fs::remove_file(target);
    }
    result
}

async fn download(
    http: &reqwest::Client,
    asset_url: &str,
    sums_url: &str,
    asset_name: &str,
    target: &Path,
    mut progress: impl FnMut(Option<u64>, u64),
) -> Result<()> {
    let (asset_url, sums_url) = (check_url(asset_url)?, check_url(sums_url)?);
    let sums = unless_stalled(async { open(http, sums_url).await?.text().await.map_err(download_failed) }).await?;
    let expected = parse_checksums(&sums)
        .remove(asset_name)
        .ok_or_else(|| Error::Api(format!("SHA256SUMS lists no checksum for {asset_name}, so the download can't be verified.")))?;
    let mut res = unless_stalled(open(http, asset_url)).await?;
    let length = res.content_length();
    let mut sha = Sha256::new();
    let mut received = 0;
    let mut file = fs::File::create(target)?;
    while let Some(chunk) = unless_stalled(async { res.chunk().await.map_err(download_failed) }).await? {
        file.write_all(&chunk)?;
        sha.update(&chunk);
        received += chunk.len() as u64;
        progress(length, received);
    }
    let actual = util::hex_lower(&sha.finalize());
    if actual != expected {
        let start = |hash: &str| hash.chars().take(12).collect::<String>();
        return Err(Error::Api(format!(
            "The download doesn't match its published checksum (expected {}…, got {}…). Nothing was changed.",
            start(&expected),
            start(&actual)
        )));
    }
    Ok(())
}

async fn open(http: &reqwest::Client, url: Url) -> Result<reqwest::Response> {
    let res = http.get(url).send().await.map_err(download_failed)?;
    if res.status().is_success() { Ok(res) } else { Err(Error::Api(format!("Download failed: {}", status_error(res.status())))) }
}

fn download_failed(e: reqwest::Error) -> Error {
    Error::Api(format!("Download failed: {}", http_error(e)))
}

/// Gives up when a step takes too long; otherwise the state would stay "downloading" and no new attempt could start
/// until a restart.
async fn unless_stalled<T>(step: impl Future<Output = Result<T>>) -> Result<T> {
    let stalled = |_| Err(Error::Api(format!("The download stalled (no data for {} seconds). Try again.", STALL_TIMEOUT.as_secs())));
    tokio::time::timeout(STALL_TIMEOUT, step).await.unwrap_or_else(stalled)
}

// ---------------------------------------------------------------- replacing the executable

/// Where the verified download waits: "ZawSQL.update" / "ZawSQL.update.exe" next to the executable.
fn update_file_path(exe: &Path) -> PathBuf {
    let mut name = exe.file_stem().unwrap_or_default().to_os_string();
    name.push(".update");
    if let Some(ext) = exe.extension() {
        name.push(".");
        name.push(ext);
    }
    exe.with_file_name(name)
}

/// The previous executable, kept until the next start.
fn old_file_path(exe: &Path) -> PathBuf {
    let mut old = exe.as_os_str().to_os_string();
    old.push(".old");
    old.into()
}

#[cfg(unix)]
fn make_executable(path: &Path) -> io::Result<()> {
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
}
#[cfg(not(unix))]
fn make_executable(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Replaces the (no longer running) executable with `new_file`; the previous one is kept as "<exe>.old" until the
/// next start, and put back if the copy fails.
fn replace_executable(exe: &Path, new_file: &Path) -> io::Result<()> {
    let old = old_file_path(exe);
    remove_if_exists(&old)?;
    fs::rename(exe, &old)?;
    fs::copy(new_file, exe).and_then(|_| make_executable(exe)).inspect_err(|_| {
        let _ = remove_if_exists(exe);
        let _ = fs::rename(&old, exe);
    })
}

/// Helper mode of the downloaded executable ("--apply-update <exe> --parent <pid> -- <args>"): waits for the old
/// process to exit, copies itself over the executable and starts it with the given arguments. Windows doesn't let a
/// program replace the file it runs from, so this helper does it, running from the download. Returns the exit code.
pub fn apply_update(args: &[String]) -> u8 {
    let [_, exe, _, pid, ..] = args else { return 2 };
    let exe = Path::new(exe);
    if let Ok(pid) = pid.parse() {
        wait_for_exit(pid, Duration::from_secs(30));
    }
    let mut result = Ok(());
    for attempt in 0..40 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(250)); // Windows may hold the old file a moment longer
        }
        result = std::env::current_exe().and_then(|me| replace_executable(exe, &me));
        if result.is_ok() {
            break;
        }
    }
    if let Err(e) = &result {
        eprintln!("ZawSQL: the update could not be installed: {e}");
    }
    // Also after a failure: the previous version is back in place.
    let rest = args.iter().skip_while(|a| *a != "--").skip(1);
    if let Err(e) = Command::new(exe).args(rest).spawn() {
        eprintln!("ZawSQL could not be started again: {e}");
        return 1;
    }
    result.is_err().into()
}

/// Waits for the process that started this one to end.
#[cfg(unix)]
fn wait_for_exit(pid: u32, limit: Duration) {
    // Once it is gone, this process has another parent.
    let end = std::time::Instant::now() + limit;
    while std::os::unix::process::parent_id() == pid && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(windows)]
fn wait_for_exit(pid: u32, limit: Duration) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
    // SAFETY: plain calls; the handle is used only when valid (null: already gone), and closed once.
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !process.is_null() {
            WaitForSingleObject(process, limit.as_millis() as u32);
            CloseHandle(process);
        }
    }
}

/// Removes "<exe>.old" and the update file left by an earlier update. The helper that started this process may still
/// be running from the update file for a moment, so this retries in the background.
pub fn cleanup_leftovers() {
    let Some(exe) = exe_path() else { return };
    let mut files = vec![old_file_path(exe), update_file_path(exe)];
    std::thread::spawn(move || {
        for _ in 0..40 {
            files.retain(|f| remove_if_exists(f).is_err());
            if files.is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

/// The executable, when this process can replace it; the error says why not.
fn can_install() -> Result<&'static Path, String> {
    let from_source = "This copy runs from source (cargo run); updates install only into a published ZawSQL executable.";
    let exe = exe_path().ok_or(from_source)?;
    let dir = exe.parent().ok_or(from_source)?;
    let name = exe.file_stem().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    // Cargo keeps its ".fingerprint" folder next to the executables it builds (tests are a level deeper).
    let just_built = dir.ancestors().take(2).any(|d| d.join(".fingerprint").is_dir());
    if just_built || !name.starts_with("zawsql") {
        return Err(from_source.into());
    }
    let probe = dir.join(format!(".zawsql-write-test-{}", std::process::id()));
    if fs::write(&probe, []).and_then(|()| fs::remove_file(&probe)).is_err() {
        return Err(format!(
            "The folder {} isn't writable for this user, so the update can't be installed here. Download it from the release page instead.",
            dir.display()
        ));
    }
    Ok(exe)
}

/// A signed copy of ZawSQL only installs updates signed by the same publisher (the certificate subject: Artifact
/// Signing renews the certificate itself every few days). An unsigned copy (a development build, or a release made
/// before signing was set up) accepts anything that passed the checksum. Returns the reason to refuse.
fn publisher_mismatch(current: Option<&Publisher>, update: Option<&Publisher>) -> Option<String> {
    let current = current?;
    match update {
        None => Some(format!("The update isn't validly signed, but this copy of ZawSQL is signed by {}.", current.name)),
        Some(u) if u.subject != current.subject => {
            Some(format!("The update is signed by {}, not by {} like this copy of ZawSQL.", u.name, current.name))
        }
        Some(_) => None,
    }
}

/// Checks who signed the downloaded file (on Windows); deletes it when it was the wrong one.
fn verify_publisher(file: &Path) -> Result<Option<Publisher>> {
    let signer = authenticode::signer_of(file);
    match publisher_mismatch(own_signer(), signer.as_ref()) {
        None => Ok(signer),
        Some(problem) => {
            let _ = fs::remove_file(file);
            Err(Error::Api(format!("{problem} Nothing was changed.")))
        }
    }
}

/// The new process takes over: same port and configuration (the token goes in the environment, see
/// [`TOKEN_VARIABLE`]); --attach means "wait for the port to be released, and don't open another browser window" (the
/// open one reloads; a native window closes with this process, so the new one opens its own). The kind of window and
/// keep-alive mode carry over.
fn restart_arguments(o: &AppOptions, use_browser: bool, port: u16) -> Vec<String> {
    let mut args = vec!["--port".into(), port.to_string(), "--config".into(), o.config_dir.to_string_lossy().into_owned(), "--attach".into()];
    if o.no_browser {
        args.push("--no-browser".into());
    } else if o.keep_alive {
        args.push("--keep-alive".into());
    }
    if let Some(browser) = &o.browser {
        args.extend(["--browser".into(), browser.clone()]);
    } else if use_browser {
        args.push("--use-browser".into());
    }
    args
}

// ---------------------------------------------------------------- this process

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    #[default]
    Idle,
    Downloading,
    Ready,
    Error,
    Installing,
}

#[derive(Default)]
struct State {
    phase: Phase,
    latest: Option<Release>,
    received: u64,
    total: u64,
    error: Option<String>,
    /// The verified file, and who signed it.
    downloaded: Option<(PathBuf, Option<String>)>,
}

impl State {
    fn to_json(&self) -> Value {
        let signer = self.downloaded.as_ref().filter(|_| self.phase == Phase::Ready).and_then(|(_, s)| s.as_deref());
        json!({
            "state": self.phase, "received": self.received, "total": self.total, "error": self.error,
            "version": self.latest.as_ref().map(|r| &r.version), "signer": signer,
        })
    }

    fn fail(&mut self, e: &Error) {
        (self.phase, self.error, self.downloaded) = (Phase::Error, Some(e.to_string()), None);
    }
}

pub struct Updater {
    http: reqwest::Client,
    state: Arc<Mutex<State>>,
    no_window: AtomicBool,
}

impl Default for Updater {
    fn default() -> Self {
        Self::new()
    }
}

impl Updater {
    pub fn new() -> Self {
        Updater { http: http_client(), state: Arc::default(), no_window: AtomicBool::new(false) }
    }

    /// The native window isn't available: a browser window is used, also after an update restart.
    pub fn window_unavailable(&self) {
        self.no_window.store(true, atomic::Ordering::Relaxed);
    }

    pub fn version(&self) -> Value {
        let can = can_install();
        json!({
            "version": current_version(), "rid": PLATFORM, "canInstall": can.is_ok(), "reason": can.err(), "source": source(),
            "signer": own_signer().map(|s| &s.name),
        })
    }

    async fn fetch(&self, url: &str, what: &str) -> Result<Value> {
        let res = self.http.get(url).send().await.map_err(|e| Error::Api(http_error(e)))?;
        match res.status() {
            StatusCode::NOT_FOUND => Err(Error::api("No release has been published yet.")),
            StatusCode::FORBIDDEN => Err(Error::Api(format!("GitHub refused the {what} (rate limit). Try again later."))),
            s if !s.is_success() => Err(Error::Api(status_error(s))),
            _ => res.json().await.map_err(|e| Error::Api(http_error(e))),
        }
    }

    /// Release notes for "What's new": every published release after `since` up to the running version, newest first;
    /// without `since` just the running version's. Pre-releases count only when this copy is one.
    pub async fn notes(&self, since: Option<&str>) -> Result<Value> {
        let list = list_source(&source()).ok_or_else(|| Error::api("This update source has no release list."))?;
        let list = self.fetch(&list, "request").await?;
        let current = current_version();
        let pre = current.contains('-');
        let mut releases: Vec<Release> = list
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["draft"] != true && (pre || r["prerelease"] != true))
            .filter_map(Release::parse)
            .filter(|r| match since {
                None => compare_versions(&r.version, current).is_eq(),
                Some(since) => compare_versions(&r.version, current).is_le() && compare_versions(&r.version, since).is_gt(),
            })
            .collect();
        releases.sort_by(|a, b| compare_versions(&b.version, &a.version));
        releases.truncate(20);
        let shown = |r: Release| json!({"version": r.version, "name": r.name, "notes": r.notes, "page": r.page, "published": r.published});
        let releases: Vec<Value> = releases.into_iter().map(shown).collect();
        Ok(json!({ "current": current, "since": since, "releases": releases }))
    }

    pub async fn check(&self) -> Result<Value> {
        let found = self.fetch(&source(), "update check").await?;
        let rel = Release::parse(&found).ok_or_else(|| Error::api("The update source's answer isn't a release."))?;
        let asset = rel.asset(&asset_name(PLATFORM));
        let reason = can_install().and(asset.ok_or_else(no_build)).err();
        let answer = json!({
            "current": current_version(),
            "latest": rel.version,
            "newer": compare_versions(&rel.version, current_version()).is_gt(),
            "name": rel.name,
            "notes": rel.notes,
            "page": rel.page,
            "published": rel.published,
            "asset": asset,
            "canInstall": reason.is_none(),
            "reason": reason,
        });
        lock(&self.state).latest = Some(rel);
        Ok(answer)
    }

    /// Starts downloading the latest release's executable (after a check); progress via [`Updater::status`].
    pub fn start_download(&self) -> Result<Value> {
        let mut state = lock(&self.state);
        if state.phase == Phase::Downloading {
            return Ok(state.to_json());
        }
        let rel = state.latest.clone().ok_or_else(|| Error::api("Check for updates first."))?;
        if compare_versions(&rel.version, current_version()).is_le() {
            return Err(Error::Api(format!("ZawSQL {} is up to date.", current_version())));
        }
        let exe = can_install().map_err(Error::Api)?;
        let asset = rel.asset(&asset_name(PLATFORM)).cloned().ok_or_else(|| Error::Api(no_build()))?;
        let sums = rel.asset("SHA256SUMS").cloned();
        let sums = sums.ok_or_else(|| Error::api("The release has no SHA256SUMS file, so the download can't be verified."))?;
        *state = State { phase: Phase::Downloading, latest: Some(rel), total: asset.size, ..Default::default() };
        let (http, shared, target) = (self.http.clone(), self.state.clone(), update_file_path(exe));
        tokio::spawn(async move {
            let progress = |length: Option<u64>, received| {
                let mut state = lock(&shared);
                state.received = received;
                state.total = length.unwrap_or(state.total);
            };
            let done = download_verified(&http, &asset.url, &sums.url, &asset.name, &target, progress).await;
            let done = done.and_then(|()| verify_publisher(&target));
            let mut state = lock(&shared);
            match done {
                Ok(signer) => (state.phase, state.downloaded) = (Phase::Ready, Some((target, signer.map(|s| s.name)))),
                Err(e) => state.fail(&e),
            }
        });
        Ok(state.to_json())
    }

    pub fn status(&self) -> Value {
        lock(&self.state).to_json()
    }

    /// Hands over to the downloaded version: starts it in helper mode (it replaces the executable once this process
    /// has exited, then starts it on the same port and token) and stops this process. Returns the new version.
    pub fn install_and_restart(&self, opts: &AppOptions, port: u16, stopping: &CancellationToken) -> Result<String> {
        let mut state = lock(&self.state);
        let (version, update) = match (state.phase, &state.latest, &state.downloaded) {
            (Phase::Ready, Some(rel), Some((file, _))) if file.exists() => (rel.version.clone(), file.clone()),
            _ => return Err(Error::api("The update hasn't been downloaded yet.")),
        };
        let exe = can_install().map_err(Error::Api)?;
        // Again: the file sat in the folder since the download.
        verify_publisher(&update).inspect_err(|e| state.fail(e))?;
        make_executable(&update)?;
        let use_browser = opts.use_browser || self.no_window.load(atomic::Ordering::Relaxed);
        Command::new(&update)
            .arg("--apply-update")
            .arg(exe)
            .args(["--parent", &std::process::id().to_string(), "--"])
            .args(restart_arguments(opts, use_browser, port))
            .env(TOKEN_VARIABLE, &opts.token) // the helper passes its environment on to the new version
            .spawn()?;
        state.phase = Phase::Installing;
        let stopping = stopping.clone();
        tokio::spawn(async move {
            // Let the HTTP answer go out, then free the port for the new version.
            tokio::time::sleep(Duration::from_millis(400)).await;
            stopping.cancel();
        });
        Ok(version)
    }
}

fn no_build() -> String {
    format!("This release has no build for {PLATFORM}.")
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        use Ordering::*;
        for (a, b, expected) in [
            ("1.2.3", "1.2.3", Equal),
            ("v1.10.0", "1.9.9", Greater),
            ("1.2", "1.2.0", Equal),
            ("2.0.0-beta.1", "2.0.0", Less),
            ("2.0.0-beta.2", "2.0.0-beta.1", Greater),
            ("2.0.0-beta.10", "2.0.0-beta.9", Greater),
            ("2.0.0-rc.1", "2.0.0-beta.3", Greater),
            ("2.0.0-beta", "2.0.0-beta.1", Less),
            ("2.0.0-1", "2.0.0-alpha", Less),
            ("1.0.0", "1.0.1", Less),
        ] {
            assert_eq!(compare_versions(a, b), expected, "{a} and {b}");
            assert_eq!(compare_versions(b, a), expected.reverse(), "{b} and {a}");
        }
    }

    #[test]
    fn the_release_list_sits_next_to_the_latest_release() {
        assert_eq!(list_source(DEFAULT_SOURCE).unwrap(), "https://api.github.com/repos/radzaw/zawsql/releases?per_page=50");
        assert_eq!(list_source("https://mirror.example.com/feed.json"), None); // not a GitHub-style feed: no list to read
    }

    #[test]
    fn checksum_files_asset_names_and_paths() {
        let h = "a".repeat(64);
        let sums = parse_checksums(&format!("{h}  zawsql-linux-x64\n{} *zawsql-win-x64.exe\r\nnot a line\n", "B".repeat(64)));
        assert_eq!(sums["zawsql-linux-x64"], h);
        assert_eq!(sums["zawsql-win-x64.exe"], "b".repeat(64));
        assert_eq!(sums.len(), 2);
        assert_eq!(asset_name("win-x64"), "zawsql-win-x64.exe");
        assert_eq!(asset_name("osx-arm64"), "zawsql-osx-arm64");
        let apps = Path::new("apps");
        assert_eq!(update_file_path(&apps.join("ZawSQL.exe")), apps.join("ZawSQL.update.exe"));
        assert_eq!(update_file_path(&apps.join("ZawSQL")), apps.join("ZawSQL.update"));
        assert_eq!(old_file_path(&apps.join("ZawSQL.exe")), apps.join("ZawSQL.exe.old"));
    }

    #[test]
    fn the_executable_is_replaced_and_the_previous_one_kept() {
        let dir = std::env::temp_dir().join(format!("zawsql-test-{}", util::new_id()));
        fs::create_dir_all(&dir).unwrap();
        let (exe, update) = (dir.join("ZawSQL"), dir.join("ZawSQL.update"));
        fs::write(&exe, "old").unwrap();
        fs::write(&update, "new").unwrap();
        replace_executable(&exe, &update).unwrap();
        assert_eq!(fs::read_to_string(&exe).unwrap(), "new");
        assert_eq!(fs::read_to_string(dir.join("ZawSQL.old")).unwrap(), "old");
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&exe).unwrap().permissions()) & 0o777, 0o755);
        // A missing update file leaves the executable as it was.
        replace_executable(&exe, &dir.join("missing")).unwrap_err();
        assert_eq!(fs::read_to_string(&exe).unwrap(), "new");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_new_process_takes_over_port_token_and_mode() {
        let dir = std::env::temp_dir();
        let config = dir.to_str().unwrap();
        let parse = |args: &[&str]| AppOptions::parse(args, Some("token-0123456789abcdef")).unwrap();
        let o = parse(&["--no-browser", "--config", config, "--browser", "/opt/chrome"]);
        let expected = ["--port", "5300", "--config", config, "--attach", "--no-browser", "--browser", "/opt/chrome"];
        assert_eq!(restart_arguments(&o, o.use_browser, 5300), expected);
        let windowed = parse(&["--config", config]);
        assert_eq!(restart_arguments(&windowed, false, 1), ["--port", "1", "--config", config, "--attach"]);
        // The token isn't on the command line (other users can read it there): it comes through the environment.
        assert_eq!(windowed.token, "token-0123456789abcdef");
        assert!(AppOptions::parse::<&str>(&[], Some("short")).is_err());
        let browser = parse(&["--use-browser", "--keep-alive", "--config", config]);
        assert_eq!(restart_arguments(&browser, browser.use_browser, 1)[5..], ["--keep-alive", "--use-browser"]);
        // A native window that couldn't open fell back to a browser window: the new version uses one too.
        assert_eq!(restart_arguments(&windowed, true, 1)[5..], ["--use-browser"]);
        assert!(parse(&["--attach"]).attach);
    }

    #[test]
    fn a_signed_copy_only_accepts_updates_from_the_same_publisher() {
        let us = Publisher { subject: "CN=Example Ltd, O=Example Ltd, C=PL".into(), name: "Example Ltd".into() };
        let renewed = us.clone(); // Artifact Signing renews the certificate; the subject stays
        let other = Publisher { subject: "CN=Someone Else, O=Someone Else, C=US".into(), name: "Someone Else".into() };
        assert_eq!(publisher_mismatch(Some(&us), Some(&renewed)), None);
        assert!(publisher_mismatch(Some(&us), None).unwrap().contains("isn't validly signed"));
        assert!(publisher_mismatch(Some(&us), Some(&other)).unwrap().contains("signed by Someone Else, not by Example Ltd"));
        // An unsigned copy (development build, or a release from before signing) relies on the checksum alone.
        assert_eq!(publisher_mismatch(None, None), None);
        assert_eq!(publisher_mismatch(None, Some(&other)), None);
    }

    #[test]
    fn downloads_need_a_secure_connection() {
        for ok in ["https://example.com/a", "http://127.0.0.1:99/a", "http://LOCALHOST/a", "http://[::1]/a"] {
            assert!(check_url(ok).is_ok(), "{ok}");
        }
        for bad in ["http://example.com/a", "http://127.0.0.1.example.com/a", "ftp://localhost/a", "file:///etc/passwd", "nonsense"] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
    }
}
