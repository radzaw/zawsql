//! Runs the statements of a query tab and collects what each of them returned.

use crate::connections::{Slot, TabConnection};
use crate::db::Conn;
use crate::error::{Error, Result};
use crate::query_stats::{self, Counters};
use crate::read_only_guard;
use crate::sqllog::SqlLog;
use crate::tabtx::{self, TxEffect, count_changes};
use crate::values::ResultSet;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{Duration, Instant};

/// Only the first statements of a script are logged one by one.
const MAX_LOGGED: usize = 200;
/// Only the first errors are reported.
const MAX_ERRORS: usize = 100;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecRequest {
    pub statements: Vec<String>,
    pub database: Option<String>,
    #[serde(default = "default_max_rows")]
    max_rows: i64,
    #[serde(default = "default_true")]
    stop_on_error: bool,
    /// Set when the query tab is in manual-commit mode; the statements then run on its own connection.
    pub tab: Option<String>,
    /// Measure what each statement did on the server (see [`query_stats`]).
    #[serde(default)]
    stats: bool,
}

fn default_max_rows() -> i64 {
    10_000
}

pub fn default_true() -> bool {
    true
}

/// A result set of the statement with this index.
#[derive(Debug, Serialize)]
pub struct StatementSet {
    pub statement: usize,
    pub sql: String,
    #[serde(flatten)]
    pub result: ResultSet,
    /// When it was complete, in ms since the start of the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ms: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct StatementError {
    pub statement: usize,
    pub message: String,
    /// The server's error number; 0 for a statement that wasn't sent because the session is read-only.
    pub code: i32,
}

#[derive(Debug, Serialize)]
pub struct StatementStats {
    statement: usize,
    counters: Counters,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecOutcome {
    result_sets: Vec<StatementSet>,
    statements: usize,
    executed: usize,
    affected: u64,
    insert_id: Option<u64>,
    errors: Vec<StatementError>,
    database: Option<String>,
    ms: f64,
    transaction: Option<Value>,
    notes: Vec<String>,
    stats: Option<Vec<StatementStats>>,
}

/// Why a read-only session refuses the statement (which is then logged as blocked).
pub fn blocked(sql: &str, log: &SqlLog) -> Option<String> {
    let reason = read_only_guard::check(sql)?;
    log.add(format!("/* Blocked: {reason}\n{} */", sql.replace("*/", "* /")));
    Some(reason)
}

pub fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Runs the request's statements on `c`, which is the connection of `slot`; `tab` when that is a manual-commit tab's.
pub async fn execute(
    c: &mut Conn,
    slot: &Slot,
    tab: Option<&TabConnection>,
    read_only: bool,
    req: &ExecRequest,
    log: &SqlLog,
) -> Result<ExecOutcome> {
    let max_rows = usize::try_from(req.max_rows).unwrap_or(0);
    let mut out = ExecOutcome { statements: req.statements.len(), ..Default::default() };
    let mut meter = if req.stats { Meter::new(c).await? } else { None };
    let mut measuring = Duration::ZERO; // time spent reading counters, not counted as the statements' duration
    let started = Instant::now();
    for (i, sql) in req.statements.iter().enumerate() {
        if read_only && let Some(message) = blocked(sql, log) {
            out.add_error(StatementError { statement: i, message, code: 0 });
            if req.stop_on_error {
                break;
            }
            continue;
        }
        let line = (i < MAX_LOGGED).then(|| log.add(sql));
        if i == MAX_LOGGED {
            log.add(format!("/* ... {} more statements not logged */", req.statements.len() - MAX_LOGGED));
        }
        let running = slot.start();
        let sets = &mut out.result_sets;
        let mut keep = |result| sets.push(StatementSet { statement: i, sql: sql.clone(), result, ms: Some(ms(started.elapsed() - measuring)) });
        let done = c.run(sql, max_rows, Some(&running.token), &mut keep).await;
        drop(running);
        if let Some(line) = line {
            log.finish(line);
        }
        match done {
            Ok(r) => {
                out.affected += r.affected;
                if r.insert_id > 0 {
                    out.insert_id = Some(r.insert_id);
                }
                out.executed += 1;
                if let Some(tab) = tab {
                    track(c, tab, sql, log, &mut out.notes).await?;
                }
            }
            Err(Error::Db { code, message }) => {
                log.add(format!("/* SQL Error ({code}): {message} */"));
                out.add_error(StatementError { statement: i, message, code });
                if let Some(tab) = tab {
                    out.notes.extend(note_lock_error(tab, code));
                }
                if req.stop_on_error {
                    break;
                }
            }
            Err(e) => return Err(e),
        }
        if i < query_stats::MAX_STATEMENTS
            && let Some(m) = &mut meter
        {
            let before = Instant::now();
            match m.measure(c, i).await {
                Ok(()) => {}
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(_) => meter = None,
            }
            measuring += before.elapsed();
        }
    }
    out.ms = ms(started.elapsed() - measuring);
    out.database = c.scalar(None, "SELECT DATABASE()", &[]).await?;
    c.note_database(out.database.clone());
    out.transaction = tab.map(TabConnection::state);
    out.stats = meter.map(|m| m.stats);
    Ok(out)
}

impl ExecOutcome {
    fn add_error(&mut self, e: StatementError) {
        if self.errors.len() < MAX_ERRORS {
            self.errors.push(e);
        }
    }
}

/// Keeps track of the tab's open transaction after a statement that ran.
async fn track(c: &mut Conn, tab: &TabConnection, sql: &str, log: &SqlLog, notes: &mut Vec<String>) -> Result<()> {
    let effect = tabtx::classify(sql);
    if effect != TxEffect::Autocommit {
        notes.extend(tabtx::apply(&tab.tx, sql, effect));
        return Ok(());
    }
    // SET autocommit = 1 would commit and leave manual mode behind the UI's back.
    let changes = tab.tx.changes();
    if changes > 0 {
        notes.push(format!("Changing autocommit committed the open transaction ({}).", count_changes(changes)));
    }
    tab.tx.reset();
    c.exec(Some(log), "SET autocommit = 0", &[]).await?;
    notes.push("This tab keeps autocommit off; switch to Auto-commit with the toolbar button instead.".into());
    Ok(())
}

/// What a deadlock or a lock wait timeout did to the open transaction.
fn note_lock_error(tab: &TabConnection, code: i32) -> Option<String> {
    let changes = tab.tx.changes();
    match code {
        _ if changes == 0 => None,
        1213 => {
            tab.tx.reset();
            Some(format!("The server rolled back the whole transaction ({}) to resolve a deadlock.", count_changes(changes)))
        }
        1205 => Some("Only the statement that waited was undone; the transaction is still open.".into()),
        _ => None,
    }
}

/// Measures statements by the session's counters.
struct Meter {
    last: Counters,
    /// What reading the counters adds to them.
    overhead: Counters,
    stats: Vec<StatementStats>,
}

impl Meter {
    /// Two reads up front measure what reading the counters costs. `None` when the server refuses them.
    async fn new(c: &mut Conn) -> Result<Option<Meter>> {
        let reads = async { Ok((query_stats::read(c).await?, query_stats::read(c).await?)) };
        match reads.await {
            Ok((first, last)) => {
                let overhead = query_stats::delta(&first, &last, &Counters::new());
                Ok(Some(Meter { last, overhead, stats: vec![] }))
            }
            Err(Error::Db { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn measure(&mut self, c: &mut Conn, statement: usize) -> Result<()> {
        let now = query_stats::read(c).await?;
        self.stats.push(StatementStats { statement, counters: query_stats::delta(&self.last, &now, &self.overhead) });
        self.last = now;
        Ok(())
    }
}
