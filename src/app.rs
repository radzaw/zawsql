//! The application: shared state and the local web server the UI talks to. Used by the executable and the tests.

use crate::api;
use crate::connections::ConnectionManager;
use crate::error::Result;
use crate::heartbeat::Heartbeat;
use crate::importer::ImportStore;
use crate::options::AppOptions;
use crate::sessions::SessionStore;
use crate::updater::Updater;
use crate::util;
use crate::window::AppWindow;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Largest request body, except for uploads of import files.
const MAX_BODY: usize = 256 * 1024 * 1024;

#[derive(rust_embed::RustEmbed)]
#[folder = "src/ZawSQL/wwwroot"]
struct Assets;

/// Everything the request handlers share; cheap to clone.
#[derive(Clone)]
pub struct App(Arc<AppState>);

pub struct AppState {
    pub opts: AppOptions,
    /// The port the server listens on.
    pub port: u16,
    pub boot: BootCodes,
    pub store: SessionStore,
    pub connections: ConnectionManager,
    pub heartbeat: Heartbeat,
    pub window: AppWindow,
    pub imports: ImportStore,
    pub updater: Updater,
    /// Triggered to end the application (File > Exit, the last window closed, an update being installed).
    pub stopping: CancellationToken,
}

impl Deref for App {
    type Target = AppState;
    fn deref(&self) -> &AppState {
        &self.0
    }
}

/// A started application.
pub struct Server {
    pub app: App,
    serving: tokio::task::JoinHandle<()>,
}

impl Server {
    /// Starts listening. Loopback only: the backend must never be reachable from the network.
    pub async fn start(opts: AppOptions) -> Result<Server> {
        create_private_dir(&opts.config_dir)?;
        let store = SessionStore::open(&opts.config_dir)?;
        let listener = bind(&opts).await?;
        let (gone_tx, mut gone) = mpsc::unbounded_channel::<String>();
        let app = App(Arc::new(AppState {
            port: listener.local_addr()?.port(),
            boot: BootCodes::new(opts.token.clone()),
            store,
            connections: ConnectionManager::default(),
            heartbeat: Heartbeat::new(gone_tx),
            window: AppWindow::new(opts.config_dir.clone()),
            imports: ImportStore::new(),
            updater: Updater::new(),
            stopping: CancellationToken::new(),
            opts,
        }));
        // A closed window's manual-commit tabs are closed too, which rolls back their transactions (and frees their locks).
        let a = app.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    page = gone.recv() => match page {
                        Some(page) => a.connections.close_tabs_of_page(&page).await,
                        None => return,
                    },
                    _ = a.stopping.cancelled() => return,
                }
            }
        });
        let router = router(app.clone());
        let stopping = app.stopping.clone();
        let serving = tokio::spawn(async move {
            let serve = axum::serve(listener, router).with_graceful_shutdown(stopping.clone().cancelled_owned());
            // Requests still running get a moment to finish.
            let limit = async {
                stopping.cancelled().await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            };
            tokio::select! { _ = serve.into_future() => {}, _ = limit => {} }
        });
        Ok(Server { app, serving })
    }

    /// Waits until the application is told to stop, then closes all connections.
    pub async fn run(self) {
        self.app.stopping.cancelled().await;
        let _ = self.serving.await;
        self.app.imports.close().await;
        self.app.connections.disconnect_all().await;
    }

    pub async fn stop(self) {
        self.app.stopping.cancel();
        self.run().await;
    }
}

async fn bind(opts: &AppOptions) -> Result<TcpListener> {
    let mut attempt = 0;
    loop {
        match TcpListener::bind((Ipv4Addr::LOCALHOST, opts.port)).await {
            Ok(l) => return Ok(l),
            // After a self-update the previous process is still releasing the port: retry for a while.
            Err(_) if opts.attach && attempt < 80 => attempt += 1,
            Err(e) => return Err(crate::error::Error::api(format!("Cannot listen on 127.0.0.1:{}: {e}", opts.port))),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Saved sessions and their key live here: other users of the machine get no access (when it is created).
fn create_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

fn router(app: App) -> Router {
    Router::new()
        .nest("/api", api::routes().layer(middleware::from_fn_with_state(app.clone(), require_token)))
        // Outside /api: the page has no token yet. It trades the one-time code of its URL for it.
        .route("/boot", post(boot))
        .fallback(asset)
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(app)
}

/// Every API call must carry the per-process token, so other local web pages can't drive the backend.
async fn require_token(State(app): State<App>, req: Request, next: Next) -> Response {
    let supplied = match req.headers().get("X-Token") {
        Some(h) => h.as_bytes().to_vec(),
        None => query_token(req.uri().query().unwrap_or_default()),
    };
    if same_bytes(&supplied, app.opts.token.as_bytes()) { next.run(req).await } else { StatusCode::UNAUTHORIZED.into_response() }
}

/// The token from the query string (tokens need no URL decoding).
fn query_token(query: &str) -> Vec<u8> {
    query.split('&').find_map(|p| p.strip_prefix("token=")).unwrap_or_default().as_bytes().to_vec()
}

/// Compares in a time that doesn't depend on where the difference is.
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && std::hint::black_box(a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y))) == 0
}

async fn boot(State(app): State<App>, headers: HeaderMap) -> Response {
    let code = headers.get("X-Boot").and_then(|h| h.to_str().ok()).unwrap_or_default();
    match app.boot.redeem(code) {
        Some(token) => Json(serde_json::json!({ "token": token })).into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}

/// The UI's files, embedded in the executable.
async fn asset(req: Request) -> Response {
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let path = match req.uri().path().trim_start_matches('/') {
        "" => "index.html",
        p => p,
    };
    let Some(file) = Assets::get(path) else { return StatusCode::NOT_FOUND.into_response() };
    let etag = format!("\"{}\"", util::hex_lower(&file.metadata.sha256_hash()[..16]));
    let unchanged = req.headers().get(header::IF_NONE_MATCH).is_some_and(|v| v.as_bytes() == etag.as_bytes());
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let mime = if mime.type_() == "text" { format!("{mime}; charset=utf-8") } else { mime.to_string() };
    let mut res = if unchanged { StatusCode::NOT_MODIFIED.into_response() } else { Body::from(file.data).into_response() };
    let headers = res.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_str(&mime).expect("a MIME type is a valid header"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(header::ETAG, HeaderValue::from_str(&etag).expect("hex digits"));
    res
}

impl App {
    /// The URL that opens the UI: token, plus the saved theme so the page paints in the right colors at once.
    /// `one_time`: a one-time code in place of the token, for a URL that goes on a browser's command line, which
    /// other users of the machine can read (ps, /proc).
    pub fn launch_url(&self, one_time: bool) -> String {
        let secret = if one_time { format!("boot={}", self.boot.issue()) } else { format!("token={}", self.opts.token) };
        let mut url = format!("http://127.0.0.1:{}/#{secret}", self.port);
        if let Some(theme @ ("light" | "dark" | "system")) = self.store.load_state()["prefs"]["theme"].as_str() {
            url.push_str(&format!("&theme={theme}"));
        }
        url
    }

    /// The saved interface zoom in percent (prefs.uiZoom); 100 when unset or out of range.
    pub fn saved_zoom(&self) -> u32 {
        let zoom = self.store.load_state()["prefs"]["uiZoom"].as_u64().unwrap_or(100) as u32;
        if (crate::window::MIN_ZOOM..=crate::window::MAX_ZOOM).contains(&zoom) { zoom } else { 100 }
    }
}

/// One-time codes that open a window: each gives out the API token once, within a few minutes.
pub struct BootCodes {
    token: String,
    codes: Mutex<HashMap<String, Instant>>,
}

impl BootCodes {
    const LIFETIME: Duration = Duration::from_secs(5 * 60);

    fn new(token: String) -> Self {
        BootCodes { token, codes: Mutex::default() }
    }

    pub fn issue(&self) -> String {
        let code = util::new_id();
        self.codes.lock().unwrap().insert(code.clone(), Instant::now());
        code
    }

    /// The token for a valid, unused code (which is then used up).
    fn redeem(&self, code: &str) -> Option<String> {
        let mut codes = self.codes.lock().unwrap();
        codes.retain(|_, issued| issued.elapsed() < Self::LIFETIME);
        codes.remove(code).map(|_| self.token.clone())
    }
}
