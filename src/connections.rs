//! Open server connections of the UI's sessions.

use crate::db::Conn;
use crate::error::{Error, Result};
use crate::sessions::SessionProfile;
use crate::sqllog::SqlLog;
use crate::ssh::SshTunnel;
use crate::util;
use mysql_async::{Compression, DriverError, Opts, OptsBuilder, Pool, PoolConstraints, PoolOpts, SslOpts};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::OwnedMutexGuard;
use tokio_util::sync::CancellationToken;

/// How long a request waits for a connection that is busy with another query.
const BUSY_WAIT: Duration = Duration::from_secs(3);
/// Time limit of metadata statements.
const META_TIMEOUT: Duration = Duration::from_secs(120);

/// A connection kept open for a session or a query tab, used by one request at a time.
#[derive(Default)]
pub struct Slot {
    conn: Arc<tokio::sync::Mutex<Option<Conn>>>,
    /// Stops the statement that is running, if any.
    running: Mutex<Option<CancellationToken>>,
    thread_id: AtomicU32,
}

impl Slot {
    pub fn new(conn: Conn) -> Self {
        let thread_id = conn.thread_id().into();
        Slot { conn: Arc::new(tokio::sync::Mutex::new(Some(conn))), running: Mutex::default(), thread_id }
    }

    /// Waits a moment for the connection to be free; `busy` is the error message when it isn't.
    pub async fn acquire(&self, busy: &str) -> Result<SlotGuard> {
        match tokio::time::timeout(BUSY_WAIT, self.conn.clone().lock_owned()).await {
            Ok(guard) if guard.is_some() => Ok(SlotGuard(guard)),
            Ok(_) => Err(Error::api("The connection was closed.")),
            Err(_) => Err(Error::api(busy)),
        }
    }

    pub fn thread_id(&self) -> u32 {
        self.thread_id.load(Ordering::Relaxed)
    }

    /// Puts a new connection in place of a lost one.
    pub fn replace(&self, guard: &mut SlotGuard, conn: Conn) {
        self.thread_id.store(conn.thread_id(), Ordering::Relaxed);
        *guard.0 = Some(conn);
    }

    /// Registers the statement about to run, so [`Slot::cancel`] can stop it. Pass the token to `Conn::run`.
    pub fn start(&self) -> Running<'_> {
        let token = CancellationToken::new();
        *lock(&self.running) = Some(token.clone());
        Running { slot: self, token }
    }

    /// Stops the running statement, if any.
    pub fn cancel(&self) {
        if let Some(t) = &*lock(&self.running) {
            t.cancel();
        }
    }

    /// Stops what is running and closes the connection; the server rolls back its open transaction.
    pub async fn close(&self) {
        self.cancel();
        // A statement being killed is given time to end; after that, the connection goes when its request is done.
        if let Ok(mut guard) = tokio::time::timeout(Duration::from_secs(15), self.conn.lock()).await
            && let Some(c) = guard.take()
        {
            c.close().await;
        }
    }
}

/// Exclusive use of a [`Slot`]'s connection.
pub struct SlotGuard(OwnedMutexGuard<Option<Conn>>);

impl Deref for SlotGuard {
    type Target = Conn;
    fn deref(&self) -> &Conn {
        self.0.as_ref().expect("an acquired slot holds a connection")
    }
}
impl DerefMut for SlotGuard {
    fn deref_mut(&mut self) -> &mut Conn {
        self.0.as_mut().expect("an acquired slot holds a connection")
    }
}

/// A statement registered with [`Slot::start`]; unregistered when dropped.
pub struct Running<'a> {
    slot: &'a Slot,
    pub token: CancellationToken,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        *lock(&self.slot.running) = None;
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A query tab's own connection in manual-commit mode, with what its open transaction holds (see `tabtx`).
pub struct TabConnection {
    pub slot: Slot,
    /// The window (heartbeat page id) that opened it; closed when that window goes away.
    pub page: Option<String>,
    pub tx: OpenTx,
}

/// The open transaction of a manual-commit connection.
#[derive(Default)]
pub struct OpenTx(Mutex<TxState>);

#[derive(Debug, Clone, Copy, Default)]
struct TxState {
    /// When the first change of the open transaction ran; `None` when there is nothing to commit.
    since: Option<chrono::DateTime<chrono::Utc>>,
    /// Statements (and grid edits) in the open transaction that changed data or took locks.
    changes: u32,
}

impl OpenTx {
    pub fn changes(&self) -> u32 {
        lock(&self.0).changes
    }

    pub fn since(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        lock(&self.0).since
    }

    /// Nothing is open any more.
    pub fn reset(&self) {
        *lock(&self.0) = TxState::default();
    }

    /// A statement became part of the open transaction.
    pub fn changed(&self) {
        let mut tx = lock(&self.0);
        tx.since.get_or_insert_with(chrono::Utc::now);
        tx.changes += 1;
    }
}

impl TabConnection {
    pub fn new(conn: Conn, page: Option<String>) -> Self {
        TabConnection { slot: Slot::new(conn), page, tx: OpenTx::default() }
    }

    pub fn state(&self) -> Value {
        let tx = *lock(&self.tx.0);
        json!({
            "manual": true, "open": tx.changes > 0, "changes": tx.changes,
            "since": tx.since.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)),
            "threadId": self.slot.thread_id(),
        })
    }

    pub async fn acquire(&self) -> Result<SlotGuard> {
        self.slot.acquire("This tab's connection is busy executing another query. Wait for it to finish or stop it.").await
    }
}

/// One open server connection in the UI. The "main" connection keeps session state (USE, variables,
/// transactions) for the query tabs and row edits; metadata requests use short-lived pooled connections
/// so browsing the tree never waits for a long running query.
pub struct DbSession {
    pub id: String,
    pub profile: SessionProfile,
    opts: Opts,
    pool: Pool,
    pub main: Slot,
    /// SSH tunnel all connections of this session go through, if enabled.
    pub tunnel: Option<SshTunnel>,
    /// Own connections of query tabs in manual-commit mode, by tab id.
    tabs: Mutex<HashMap<String, Arc<TabConnection>>>,
}

impl DbSession {
    pub fn tab(&self, id: &str) -> Option<Arc<TabConnection>> {
        lock(&self.tabs).get(id).cloned()
    }

    /// Adds a tab's connection; when there is one already, that one is returned as the error.
    pub fn add_tab(&self, id: &str, tab: Arc<TabConnection>) -> Result<(), Arc<TabConnection>> {
        match lock(&self.tabs).entry(id.to_string()) {
            std::collections::hash_map::Entry::Occupied(e) => Err(e.get().clone()),
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(tab);
                Ok(())
            }
        }
    }

    pub fn remove_tab(&self, id: &str) -> Option<Arc<TabConnection>> {
        lock(&self.tabs).remove(id)
    }

    fn take_tabs(&self, which: impl Fn(&TabConnection) -> bool) -> Vec<Arc<TabConnection>> {
        lock(&self.tabs).extract_if(|_, t| which(t)).map(|(_, t)| t).collect()
    }

    /// Re-establishes the SSH tunnel if it dropped.
    pub async fn ensure_tunnel(&self, log: &SqlLog) -> Result<()> {
        match &self.tunnel {
            Some(t) => t.ensure_connected(log).await,
            None => Ok(()),
        }
    }

    /// Opens a connection like the main one; read-only sessions make the server itself reject data changes.
    pub async fn open_main(&self, log: &SqlLog, ct: &CancellationToken) -> Result<Conn> {
        Ok(open_main(&self.profile, &self.opts, log, ct).await?.0)
    }

    /// A pooled connection for metadata requests.
    pub async fn open_meta(&self, ct: &CancellationToken) -> Result<Conn> {
        self.ensure_tunnel(&SqlLog::new()).await?;
        let inner = within(&self.profile, ct, self.pool.get_conn()).await?.map_err(|e| connect_error(&self.profile, e))?;
        Conn::new(inner, self.opts.clone(), Some(META_TIMEOUT), ct.clone()).await
    }

    /// The main connection for this request alone, transparently reconnected if the server dropped it.
    pub async fn acquire_main(&self, log: &SqlLog, ct: &CancellationToken) -> Result<SlotGuard> {
        let mut c = self.main.acquire("The connection is busy executing another query. Wait for it to finish or stop it.").await?;
        self.ensure_tunnel(log).await?;
        c.bind(ct.clone());
        if c.ping().await {
            return Ok(c);
        }
        log.add("/* Connection to server lost, reconnecting ... */");
        let mut fresh = self.open_main(log, ct).await?;
        if let Some(db) = c.database() {
            fresh.use_db(db).await?;
        }
        log.add(format!("/* Reconnected. Thread-ID: {} */", fresh.thread_id()));
        self.main.replace(&mut c, fresh);
        Ok(c)
    }

    async fn close(&self) {
        self.main.close().await;
        // Closing a tab connection rolls back its open transaction on the server.
        for t in self.take_tabs(|_| true) {
            t.slot.close().await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), self.pool.clone().disconnect()).await;
        if let Some(t) = &self.tunnel {
            t.close().await;
        }
    }
}

/// Opens a connection for one use, outside any session (connection test).
pub async fn open_single(p: &SessionProfile, password: &str, tunnel_port: Option<u16>, ct: &CancellationToken) -> Result<Conn> {
    let (inner, opts) = dial(p, options(p, password, tunnel_port), ct).await?;
    Conn::new(inner, opts, Some(Duration::from_secs(30)), ct.clone()).await
}

/// Connection options; with an SSH tunnel, connections go to its local port instead.
fn options(p: &SessionProfile, password: &str, tunnel_port: Option<u16>) -> Opts {
    let socket = tunnel_port.is_none() && p.host.starts_with('/');
    let mode = p.ssl_mode.to_lowercase();
    let ssl = match mode.as_str() {
        "none" | "disabled" => None,
        "verifyca" => Some(SslOpts::default().with_danger_skip_domain_validation(true)),
        "verifyfull" => Some(SslOpts::default()),
        // Encrypted, but the server's certificate isn't checked.
        _ => Some(SslOpts::default().with_danger_accept_invalid_certs(true).with_danger_skip_domain_validation(true)),
    };
    OptsBuilder::default()
        .ip_or_hostname(if tunnel_port.is_some() { "127.0.0.1" } else { p.host.as_str() })
        .tcp_port(tunnel_port.unwrap_or(p.port))
        .socket(socket.then(|| p.host.clone()))
        .prefer_socket(socket) // never switch to a local socket on the server's word
        .user(Some(p.user.clone()))
        .pass(Some(password))
        .ssl_opts(if socket { None } else { ssl })
        .compression(p.compression.then(Compression::default))
        .client_found_rows(true)
        .setup(vec!["SET NAMES utf8mb4"]) // also after a pooled connection is reset
        .connect_attribute("program_name", "ZawSQL")
        .pool_opts(
            PoolOpts::default().with_constraints(PoolConstraints::new(0, 10).expect("0 <= 10")).with_inactive_connection_ttl(Duration::from_secs(60)),
        )
        .into()
}

/// Connects; "Preferred" SSL goes on without it when the server offers none. Returns the options that worked.
async fn dial(p: &SessionProfile, opts: Opts, ct: &CancellationToken) -> Result<(mysql_async::Conn, Opts)> {
    match within(p, ct, mysql_async::Conn::new(opts.clone())).await? {
        Ok(c) => Ok((c, opts)),
        Err(mysql_async::Error::Driver(DriverError::NoClientSslFlagFromServer)) if p.ssl_mode.eq_ignore_ascii_case("preferred") => {
            let plain: Opts = OptsBuilder::from_opts(opts).ssl_opts(None).into();
            let c = within(p, ct, mysql_async::Conn::new(plain.clone())).await?.map_err(|e| connect_error(p, e))?;
            Ok((c, plain))
        }
        Err(e) => Err(connect_error(p, e)),
    }
}

/// Applies the profile's connection timeout (and the request's cancellation) to a connection attempt.
async fn within<T>(p: &SessionProfile, ct: &CancellationToken, f: impl Future<Output = T>) -> Result<T> {
    let limit = Duration::from_secs(p.connect_timeout.clamp(1, 600) as u64);
    tokio::select! {
        r = tokio::time::timeout(limit, f) => r.map_err(|_| Error::Db { code: 1042, message: "Connect Timeout expired.".into() }),
        _ = ct.cancelled() => Err(Error::Cancelled),
    }
}

fn connect_error(p: &SessionProfile, e: mysql_async::Error) -> Error {
    match e {
        mysql_async::Error::Io(io) => {
            Error::Db { code: 1042, message: format!("Unable to connect to any of the specified MySQL hosts ({}): {io}", p.host) }
        }
        mysql_async::Error::Driver(DriverError::NoClientSslFlagFromServer) => {
            Error::Db { code: 0, message: "The server doesn't support SSL connections.".into() }
        }
        other => other.into(),
    }
}

/// Also returns the options that worked (see [`dial`]).
async fn open_main(p: &SessionProfile, opts: &Opts, log: &SqlLog, ct: &CancellationToken) -> Result<(Conn, Opts)> {
    let (inner, opts) = dial(p, opts.clone(), ct).await?;
    let mut c = Conn::new(inner, opts.clone(), None, ct.clone()).await?;
    if p.read_only {
        c.exec(Some(log), "SET SESSION TRANSACTION READ ONLY", &[]).await?;
    }
    Ok((c, opts))
}

#[derive(Default)]
pub struct ConnectionManager {
    sessions: Mutex<HashMap<String, Arc<DbSession>>>,
}

impl ConnectionManager {
    pub async fn connect(
        &self,
        p: SessionProfile,
        password: &str,
        ssh_secret: Option<&str>,
        log: &SqlLog,
        ct: &CancellationToken,
    ) -> Result<Arc<DbSession>> {
        let tunnel = if p.ssh_enabled { Some(SshTunnel::open(&p, ssh_secret, log).await?) } else { None };
        log.add(format!(
            "/* Connecting to {}{}{} as {}, using password: {} ... */",
            p.host,
            if p.host.starts_with('/') { String::new() } else { format!(":{}", p.port) },
            if tunnel.is_some() { " through SSH" } else { "" },
            p.user,
            if password.is_empty() { "No" } else { "Yes" }
        ));
        let opts = options(&p, password, tunnel.as_ref().map(|t| t.local_port()));
        let opened = async { open_main(&p, &opts, log, ct).await };
        let (main, opts) = match opened.await {
            Ok(r) => r,
            Err(e) => {
                if let Some(t) = &tunnel {
                    t.close().await;
                }
                return Err(e);
            }
        };
        log.add(format!("/* Connected. Thread-ID: {}{} */", main.thread_id(), if p.read_only { ", read-only mode" } else { "" }));
        let s = Arc::new(DbSession {
            id: util::new_id()[..12].to_string(),
            profile: p,
            pool: Pool::new(opts.clone()),
            opts,
            main: Slot::new(main),
            tunnel,
            tabs: Mutex::default(),
        });
        lock(&self.sessions).insert(s.id.clone(), s.clone());
        Ok(s)
    }

    /// A connected session of the given saved profile, if any.
    pub fn find_by_profile(&self, profile_id: &str) -> Option<Arc<DbSession>> {
        lock(&self.sessions).values().find(|s| s.profile.id.as_deref() == Some(profile_id)).cloned()
    }

    pub fn get(&self, id: &str) -> Result<Arc<DbSession>> {
        let found = lock(&self.sessions).get(id).cloned();
        found.ok_or_else(|| Error::api("This session is not connected. Open it again from the session manager."))
    }

    fn all(&self) -> Vec<Arc<DbSession>> {
        lock(&self.sessions).values().cloned().collect()
    }

    /// Closes the manual-commit tab connections a window opened; the server rolls back their open transactions.
    pub async fn close_tabs_of_page(&self, page: &str) {
        for s in self.all() {
            for t in s.take_tabs(|t| t.page.as_deref() == Some(page)) {
                t.slot.close().await;
            }
        }
    }

    pub async fn disconnect(&self, id: &str) {
        let removed = lock(&self.sessions).remove(id);
        if let Some(s) = removed {
            s.close().await;
        }
    }

    pub async fn disconnect_all(&self) {
        let all: Vec<_> = lock(&self.sessions).drain().map(|(_, s)| s).collect();
        futures_util::future::join_all(all.iter().map(|s| s.close())).await;
    }
}

/// What the UI shows about a session.
pub async fn info(s: &DbSession, log: &SqlLog, ct: &CancellationToken) -> Result<Value> {
    let mut c = s.open_meta(ct).await?;
    let log = Some(log);
    let rows = c.rows(log, "SELECT VERSION() AS version, @@version_comment AS comment, CURRENT_USER() AS user", &[]).await?;
    let r = rows.into_iter().next().unwrap_or_default();
    let uptime = c.rows(log, "SHOW GLOBAL STATUS LIKE 'Uptime'", &[]).await?;
    let p = &s.profile;
    let version = r.str("version");
    Ok(json!({
        "sid": s.id,
        "profileId": p.id,
        "name": p.name,
        "host": p.host,
        "port": p.port,
        "user": r.get("user"),
        "isMariaDb": util::contains_ignore_case(&version, "mariadb"),
        "version": version,
        "versionComment": r.get("comment"),
        "uptime": uptime.first().and_then(|r| r.get("Value")),
        "threadId": s.main.thread_id(),
        "readOnly": p.read_only,
        "color": p.color,
        "production": p.production,
        "ssh": p.ssh_enabled.then(|| format!("{}@{}", p.ssh_user.as_deref().unwrap_or_default(), p.ssh_host.as_deref().unwrap_or_default())),
    }))
}
