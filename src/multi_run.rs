//! Runs the same statements on several saved sessions: a connected session is used as it is (its password may have been
//! typed rather than saved), any other is connected for the run with its saved settings (SSH tunnel included) and
//! disconnected afterwards. Up to four servers run at once. Read-only sessions refuse changes like in a query tab.

use crate::app::App;
use crate::db::{Conn, q};
use crate::error::{Error, Result};
use crate::exec::{StatementError, StatementSet, blocked, default_true, ms};
use crate::sessions::SessionProfile;
use crate::sqllog::SqlLog;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Instant;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

const PARALLEL: usize = 4;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiRunRequest {
    run_id: String,
    /// Ids of saved sessions.
    sessions: Vec<String>,
    statements: Vec<String>,
    database: Option<String>,
    #[serde(default = "default_max_rows")]
    max_rows: i64,
    #[serde(default = "default_true")]
    stop_on_error: bool,
}

fn default_max_rows() -> i64 {
    1000
}

#[derive(Serialize)]
pub struct MultiRunResult {
    servers: Vec<ServerResult>,
    cancelled: bool,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerResult {
    session: String,
    name: String,
    ok: bool,
    /// Why the run ended on this server, other than through a statement's error.
    error: Option<String>,
    production: bool,
    read_only: bool,
    executed: usize,
    affected: u64,
    ms: f64,
    result_sets: Vec<StatementSet>,
    errors: Vec<StatementError>,
    #[serde(skip)]
    log: SqlLog,
}

/// The runs in progress, by run id.
fn running() -> MutexGuard<'static, HashMap<String, CancellationToken>> {
    static RUNNING: LazyLock<Mutex<HashMap<String, CancellationToken>>> = LazyLock::new(Mutex::default);
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Stops a run; false when there is none with this id.
pub fn cancel(run_id: &str) -> bool {
    let run = running().get(run_id).cloned();
    run.inspect(CancellationToken::cancel).is_some()
}

pub async fn run(app: &App, req: &MultiRunRequest, log: &SqlLog, ct: &CancellationToken) -> Result<MultiRunResult> {
    if req.sessions.is_empty() {
        return Err(Error::api("Choose at least one server."));
    }
    if req.statements.is_empty() {
        return Err(Error::api("Nothing to run."));
    }
    let stop = ct.child_token();
    running().insert(req.run_id.clone(), stop.clone());
    let gate = Semaphore::new(PARALLEL);
    let mut seen = HashSet::new();
    let servers = req.sessions.iter().filter(|id| seen.insert(*id)).map(|id| run_one(app, id, req, &gate, &stop));
    let servers = futures_util::future::join_all(servers).await;
    running().remove(&req.run_id);

    // Each server's statements in the SQL log, one server after the other, under a header.
    for s in &servers {
        let outcome = match &s.error {
            Some(e) => format!("failed – {}", e.replace("*/", "* /")),
            None => format!("{} of {} statements in {:.0} ms", s.executed, req.statements.len(), s.ms),
        };
        log.add(format!("/* On \"{}\": {outcome} */", s.name));
        for line in s.log.snapshot() {
            log.add_copy(line);
        }
    }
    Ok(MultiRunResult { servers, cancelled: stop.is_cancelled() })
}

/// Never fails: one server's error must not lose the other servers' results.
async fn run_one(app: &App, id: &str, req: &MultiRunRequest, gate: &Semaphore, ct: &CancellationToken) -> ServerResult {
    let mut res = ServerResult { session: id.to_string(), ..Default::default() };
    let done = match app.store.get(id) {
        None => Err(Error::api("The saved session no longer exists.")),
        Some(profile) => {
            res.name = profile.name.clone();
            res.production = profile.production;
            res.read_only = profile.read_only;
            // Closing the semaphore is the only other way to fail, and nobody does.
            match ct.run_until_cancelled(gate.acquire()).await {
                Some(Ok(_turn)) => {
                    let started = Instant::now();
                    let done = connect_and_run(app, id, profile, req, ct, &mut res).await;
                    res.ms = ms(started.elapsed());
                    done
                }
                _ => Err(Error::Cancelled),
            }
        }
    };
    res.error = done.err().map(|e| match e {
        Error::Cancelled => "Stopped.".into(),
        Error::Db { .. } if ct.is_cancelled() => "Stopped.".into(),
        Error::SshHostKeyUnknown { .. } => "The SSH host key isn't trusted yet; connect it once from the session manager to confirm it.".into(),
        e => e.to_string(),
    });
    res.ok = res.error.is_none() && res.errors.is_empty();
    res
}

async fn connect_and_run(
    app: &App,
    id: &str,
    profile: SessionProfile,
    req: &MultiRunRequest,
    ct: &CancellationToken,
    res: &mut ServerResult,
) -> Result<()> {
    let log = res.log.clone();
    if let Some(connected) = app.connections.find_by_profile(id) {
        // Its own connection, so a query running in a tab of that session isn't disturbed.
        connected.ensure_tunnel(&log).await?;
        let mut c = connected.open_main(&log, ct).await?;
        let done = run_statements(&mut c, req, &log, res).await;
        c.close().await;
        return done;
    }
    let password = app.store.get_password(id);
    if password.is_none() && !profile.save_password {
        return Err(Error::api("Its password isn't saved; connect it from the session manager first."));
    }
    let ssh_secret = app.store.get_ssh_secret(id);
    let temporary = app.connections.connect(profile, password.as_deref().unwrap_or_default(), ssh_secret.as_deref(), &log, ct).await?;
    let done = match temporary.main.acquire("The connection is busy.").await {
        Ok(mut c) => run_statements(&mut c, req, &log, res).await,
        Err(e) => Err(e),
    };
    app.connections.disconnect(&temporary.id).await;
    done
}

async fn run_statements(c: &mut Conn, req: &MultiRunRequest, log: &SqlLog, res: &mut ServerResult) -> Result<()> {
    if let Some(db) = req.database.as_deref().filter(|d| !d.is_empty()) {
        log.add(format!("USE {}", q(db)));
        c.use_db(db).await?;
    }
    let max_rows = usize::try_from(req.max_rows).unwrap_or(0);
    for (i, sql) in req.statements.iter().enumerate() {
        let error = if res.read_only
            && let Some(message) = blocked(sql, log)
        {
            StatementError { statement: i, message, code: 0 }
        } else {
            let line = log.add(sql);
            let sets = &mut res.result_sets;
            let mut keep = |result| sets.push(StatementSet { statement: i, sql: sql.clone(), result, ms: None });
            let done = c.run(sql, max_rows, None, &mut keep).await;
            log.finish(line);
            match done {
                Ok(r) => {
                    res.affected += r.affected;
                    res.executed += 1;
                    continue;
                }
                Err(Error::Db { code, message }) => {
                    log.add(format!("/* SQL Error ({code}): {message} */"));
                    StatementError { statement: i, message, code }
                }
                Err(e) => return Err(e),
            }
        };
        res.errors.push(error);
        if req.stop_on_error {
            break;
        }
    }
    Ok(())
}
