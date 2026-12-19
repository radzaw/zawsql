//! Running statements: query tabs, grid edits, EXPLAIN, manual-commit tabs, maintenance and multi-server runs.

use super::{Nothing, Params, Payload, require_writable, run, run_sync};
use crate::app::App;
use crate::connections::{DbSession, SlotGuard, TabConnection};
use crate::db::{Conn, q};
use crate::error::{Error, Result};
use crate::exec::{self, ExecRequest};
use crate::explainer;
use crate::maintenance::{self, MaintenanceRequest};
use crate::multi_run::{self, MultiRunRequest};
use crate::row_writer::{self, RowOp};
use crate::sqllog::SqlLog;
use crate::table_meta;
use crate::tabtx;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/s/{sid}/rows", post(edit_rows))
        .route("/s/{sid}/exec", post(execute))
        .route("/s/{sid}/explain", post(explain))
        .route("/s/{sid}/cancel", post(cancel))
        .route("/s/{sid}/tx/{tab}", get(tx_state))
        .route("/s/{sid}/tx/{tab}/start", post(tx_start))
        .route("/s/{sid}/tx/{tab}/commit", post(tx_commit))
        .route("/s/{sid}/tx/{tab}/rollback", post(tx_rollback))
        .route("/s/{sid}/tx/{tab}/close", post(tx_close))
        .route("/s/{sid}/maintenance", post(maintain))
        .route("/multi/run", post(multi_run))
        .route("/multi/cancel", post(multi_cancel))
}

/// The manual-commit connection of a query tab, when the request names one. A tab that expects one but has none (the
/// session reconnected) is an error, never a silent fallback to auto-commit.
fn find_tab(ses: &DbSession, tab: Option<&str>) -> Result<Option<Arc<TabConnection>>> {
    let Some(id) = tab else { return Ok(None) };
    let gone = "This tab's manual-commit connection is gone, so any open transaction was rolled back. Switch manual commit on again.";
    ses.tab(id).map(Some).ok_or_else(|| Error::api(gone))
}

/// The connection statements run on: the manual-commit tab's own, else the session's main one.
async fn acquire(ses: &DbSession, tab: Option<&TabConnection>, log: &SqlLog, ct: &CancellationToken) -> Result<SlotGuard> {
    match tab {
        Some(t) => tabtx::acquire(ses, t, log, ct).await,
        None => ses.acquire_main(log, ct).await,
    }
}

async fn switch_database(c: &mut Conn, db: Option<&str>, log: &SqlLog) -> Result<()> {
    if let Some(db) = db.filter(|d| !d.is_empty() && c.database() != Some(d)) {
        log.add(format!("USE {}", q(db)));
        c.use_db(db).await?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct RowsRequest {
    db: String,
    table: String,
    ops: Vec<RowOp>,
    tab: Option<String>,
}

async fn edit_rows(State(app): State<App>, Path(sid): Path<String>, Payload(req): Payload<RowsRequest>) -> Response {
    run(|log, ct| async move {
        let ses = app.connections.get(&sid)?;
        require_writable(&ses)?;
        let m = {
            let mut c = ses.open_meta(&ct).await?;
            table_meta::load(&mut c, None, &req.db, &req.table).await?
        };
        if m.is_view {
            return Err(Error::api("Views are read-only in the data grid."));
        }
        // Edits in the result grid of a manual-commit tab become part of its transaction (and can't wait for its own locks).
        let tab = find_tab(&ses, req.tab.as_deref())?;
        let mut c = acquire(&ses, tab.as_deref(), &log, &ct).await?;
        let mut results = vec![];
        for op in &req.ops {
            results.push(row_writer::apply(&mut c, &log, &m, &req.db, &req.table, op).await?);
            if let Some(t) = &tab {
                t.tx.changed();
            }
        }
        Ok(results)
    })
    .await
}

async fn execute(State(app): State<App>, Path(sid): Path<String>, Payload(req): Payload<ExecRequest>) -> Response {
    run(|log, ct| async move {
        let ses = app.connections.get(&sid)?;
        let tab = find_tab(&ses, req.tab.as_deref())?;
        let mut c = acquire(&ses, tab.as_deref(), &log, &ct).await?;
        switch_database(&mut c, req.database.as_deref(), &log).await?;
        let slot = tab.as_ref().map_or(&ses.main, |t| &t.slot);
        exec::execute(&mut c, slot, tab.as_deref(), ses.profile.read_only, &req, &log).await
    })
    .await
}

#[derive(Deserialize)]
struct ExplainRequest {
    sql: String,
    database: Option<String>,
    #[serde(default)]
    analyze: bool,
    tab: Option<String>,
}

/// On the session's (or tab's) own connection, so temporary tables and variables are visible.
async fn explain(State(app): State<App>, Path(sid): Path<String>, Payload(req): Payload<ExplainRequest>) -> Response {
    run(|log, ct| async move {
        let ses = app.connections.get(&sid)?;
        let tab = find_tab(&ses, req.tab.as_deref())?;
        let mut c = acquire(&ses, tab.as_deref(), &log, &ct).await?;
        switch_database(&mut c, req.database.as_deref(), &log).await?;
        explainer::explain(&mut c, &log, &req.sql, req.analyze).await
    })
    .await
}

#[derive(Deserialize)]
struct CancelQuery {
    tab: Option<String>,
}

async fn cancel(State(app): State<App>, Path(sid): Path<String>, Params(query): Params<CancelQuery>) -> Response {
    run_sync(move || {
        let ses = app.connections.get(&sid)?;
        match query.tab.and_then(|id| ses.tab(&id)) {
            Some(t) => t.slot.cancel(),
            None => ses.main.cancel(),
        }
        Ok(Nothing)
    })
    .await
}

async fn tx_state(State(app): State<App>, Path((sid, tab)): Path<(String, String)>) -> Response {
    run_sync(move || Ok(app.connections.get(&sid)?.tab(&tab).map_or(json!({ "manual": false }), |t| t.state()))).await
}

#[derive(Deserialize)]
struct TxStartRequest {
    database: Option<String>,
    page: Option<String>,
}

async fn tx_start(State(app): State<App>, Path((sid, tab)): Path<(String, String)>, Payload(req): Payload<TxStartRequest>) -> Response {
    run(|log, ct| async move {
        let ses = app.connections.get(&sid)?;
        Ok(tabtx::start(&ses, &tab, req.database.as_deref(), req.page, &log, &ct).await?.state())
    })
    .await
}

async fn tx_commit(State(app): State<App>, Path((sid, tab)): Path<(String, String)>) -> Response {
    run(|log, ct| async move { tabtx::finish(&*app.connections.get(&sid)?, &tab, true, &log, &ct).await }).await
}

async fn tx_rollback(State(app): State<App>, Path((sid, tab)): Path<(String, String)>) -> Response {
    run(|log, ct| async move { tabtx::finish(&*app.connections.get(&sid)?, &tab, false, &log, &ct).await }).await
}

#[derive(Deserialize)]
struct TxCloseQuery {
    /// "commit" or "rollback": what to do with an open transaction.
    then: Option<String>,
}

async fn tx_close(State(app): State<App>, Path((sid, tab)): Path<(String, String)>, Params(query): Params<TxCloseQuery>) -> Response {
    run(|log, ct| async move { tabtx::close(&*app.connections.get(&sid)?, &tab, query.then.as_deref(), &log, &ct).await }).await
}

async fn maintain(State(app): State<App>, Path(sid): Path<String>, Payload(req): Payload<MaintenanceRequest>) -> Response {
    run(|log, ct| async move {
        let ses = app.connections.get(&sid)?;
        let sql = maintenance::build_sql(&req)?;
        if ses.profile.read_only && !maintenance::is_read_only(&req.op) {
            return Err(Error::api("Only CHECK and CHECKSUM are available in read-only mode."));
        }
        let mut c = ses.open_meta(&ct).await?;
        c.timeout = None; // OPTIMIZE / REPAIR can take a long time on big tables
        c.query(Some(&log), &sql, &[]).await
    })
    .await
}

async fn multi_run(State(app): State<App>, Payload(req): Payload<MultiRunRequest>) -> Response {
    run(|log, ct| async move { multi_run::run(&app, &req, &log, &ct).await }).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MultiCancelRequest {
    run_id: String,
}

async fn multi_cancel(Payload(req): Payload<MultiCancelRequest>) -> Response {
    run_sync(move || Ok(json!({ "cancelled": multi_run::cancel(&req.run_id) }))).await
}
