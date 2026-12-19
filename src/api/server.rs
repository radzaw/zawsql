//! The Host tab and the user manager: server information, settings, logs, monitoring, replication and accounts.
//! Pages that are polled or browsed keep their statements out of the SQL log.

use super::{Nothing, Params, Payload, meta, require_writable};
use crate::app::App;
use crate::error::Error;
use crate::{binlog, fragmentation, health_report, insight, replication, server_logs, server_monitor, server_settings, user_admin};
use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use serde::Deserialize;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/s/{sid}/host", get(host))
        .route("/s/{sid}/monitor", get(monitor))
        .route("/s/{sid}/insight/queries", get(top_queries))
        .route("/s/{sid}/insight/slowlog", get(slow_log))
        .route("/s/{sid}/insight/locks", get(locks))
        .route("/s/{sid}/insight/reset", post(reset_digests))
        .route("/s/{sid}/replication", get(replication_status))
        .route("/s/{sid}/replication/{action}", post(replication_action))
        .route("/s/{sid}/binlog/files", get(binlog_files))
        .route("/s/{sid}/binlog/events", get(binlog_events))
        .route("/s/{sid}/health", get(health))
        .route("/s/{sid}/fragmentation", get(fragmented_tables))
        .route("/s/{sid}/users", get(users))
        .route("/s/{sid}/user", get(user))
        .route("/s/{sid}/users/apply", post(apply_user))
        .route("/s/{sid}/events", get(events))
        .route("/s/{sid}/events/scheduler", post(set_scheduler))
        .route("/s/{sid}/events/action", post(event_action))
        .route("/s/{sid}/variables/set", post(set_variable))
        .route("/s/{sid}/errorlog", get(error_log))
        .route("/s/{sid}/innodb", get(innodb))
        .route("/s/{sid}/kill", post(kill))
}

const DATABASES: &str = "\
SELECT s.SCHEMA_NAME AS `Database`, s.DEFAULT_COLLATION_NAME AS `Collation`, COUNT(t.TABLE_NAME) AS `Tables`,
       SUM(t.DATA_LENGTH + t.INDEX_LENGTH) AS `Size`, MAX(t.UPDATE_TIME) AS `Last modified`
FROM information_schema.SCHEMATA s LEFT JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = s.SCHEMA_NAME
GROUP BY s.SCHEMA_NAME, s.DEFAULT_COLLATION_NAME ORDER BY s.SCHEMA_NAME";

#[derive(Deserialize)]
struct HostQuery {
    kind: String,
}

async fn host(State(app): State<App>, Path(sid): Path<String>, Params(q): Params<HostQuery>) -> Response {
    meta(app, sid, |mut c, _, log| async move {
        let (log, sql) = match q.kind.as_str() {
            "databases" => (Some(&log), DATABASES),
            "variables" => return server_settings::variables(&mut c, &log).await,
            "status" => (Some(&log), "SHOW GLOBAL STATUS"),
            "processes" => (Some(&log), "SHOW FULL PROCESSLIST"),
            "collations" => (None, "SHOW COLLATION"),
            "charsets" => (None, "SHOW CHARACTER SET"),
            "engines" => (None, "SHOW ENGINES"),
            other => return Err(Error::api(format!("Unknown host information: {other}"))),
        };
        c.query(log, sql, &[]).await
    })
    .await
}

/// One sample per call.
async fn monitor(State(app): State<App>, Path(sid): Path<String>) -> Response {
    meta(app, sid, |mut c, _, _| async move { server_monitor::sample(&mut c).await }).await
}

#[derive(Deserialize)]
struct LimitQuery {
    limit: Option<i64>,
}

async fn top_queries(State(app): State<App>, Path(sid): Path<String>) -> Response {
    meta(app, sid, |mut c, _, _| async move { insight::top_queries(&mut c).await }).await
}

async fn slow_log(State(app): State<App>, Path(sid): Path<String>, Params(q): Params<LimitQuery>) -> Response {
    meta(app, sid, move |mut c, _, _| async move { insight::slow_log(&mut c, q.limit.unwrap_or(500)).await }).await
}

async fn locks(State(app): State<App>, Path(sid): Path<String>) -> Response {
    meta(app, sid, |mut c, _, _| async move { insight::locks(&mut c).await }).await
}

async fn reset_digests(State(app): State<App>, Path(sid): Path<String>) -> Response {
    meta(app, sid, |mut c, ses, log| async move {
        require_writable(&ses)?;
        insight::reset_digests(&mut c, &log).await
    })
    .await
}

async fn replication_status(State(app): State<App>, Path(sid): Path<String>) -> Response {
    meta(app, sid, |mut c, _, _| async move { replication::status(&mut c).await }).await
}

async fn replication_action(
    State(app): State<App>,
    Path((sid, action)): Path<(String, String)>,
    Payload(r): Payload<replication::ActionRequest>,
) -> Response {
    meta(app, sid, |mut c, ses, log| async move {
        require_writable(&ses)?;
        replication::act(&mut c, &log, &action, &r).await
    })
    .await
}

async fn binlog_files(State(app): State<App>, Path(sid): Path<String>) -> Response {
    meta(app, sid, |mut c, _, _| async move { binlog::files(&mut c).await }).await
}

async fn binlog_events(State(app): State<App>, Path(sid): Path<String>, Params(q): Params<binlog::EventsQuery>) -> Response {
    meta(app, sid, |mut c, _, _| async move { binlog::events(&mut c, &q).await }).await
}

async fn health(State(app): State<App>, Path(sid): Path<String>) -> Response {
    meta(app, sid, |mut c, _, _| async move { health_report::collect(&mut c).await }).await
}

#[derive(Deserialize)]
struct FragmentationQuery {
    /// Bypasses MySQL 8's statistics cache.
    fresh: Option<bool>,
}

async fn fragmented_tables(State(app): State<App>, Path(sid): Path<String>, Params(q): Params<FragmentationQuery>) -> Response {
    meta(app, sid, move |mut c, _, _| async move { fragmentation::collect(&mut c, q.fresh == Some(true)).await }).await
}

async fn users(State(app): State<App>, Path(sid): Path<String>) -> Response {
    meta(app, sid, |mut c, _, log| async move { user_admin::list(&mut c, &log).await }).await
}

#[derive(Deserialize)]
struct UserQuery {
    user: String,
    host: String,
}

async fn user(State(app): State<App>, Path(sid): Path<String>, Params(q): Params<UserQuery>) -> Response {
    meta(app, sid, |mut c, _, log| async move { user_admin::load(&mut c, &log, &q.user, &q.host).await }).await
}

async fn apply_user(State(app): State<App>, Path(sid): Path<String>, Payload(r): Payload<user_admin::ApplyRequest>) -> Response {
    meta(app, sid, |mut c, ses, log| async move {
        require_writable(&ses)?;
        user_admin::apply(&mut c, &log, &r).await
    })
    .await
}

async fn events(State(app): State<App>, Path(sid): Path<String>) -> Response {
    meta(app, sid, |mut c, _, log| async move { server_settings::events(&mut c, &log).await }).await
}

#[derive(Deserialize)]
struct SchedulerRequest {
    on: bool,
}

async fn set_scheduler(State(app): State<App>, Path(sid): Path<String>, Payload(r): Payload<SchedulerRequest>) -> Response {
    meta(app, sid, move |mut c, ses, log| async move {
        require_writable(&ses)?;
        server_settings::set_scheduler(&mut c, &log, r.on).await
    })
    .await
}

async fn event_action(State(app): State<App>, Path(sid): Path<String>, Payload(r): Payload<server_settings::EventAction>) -> Response {
    meta(app, sid, |mut c, ses, log| async move {
        require_writable(&ses)?;
        r.run(&mut c, &log).await
    })
    .await
}

async fn set_variable(State(app): State<App>, Path(sid): Path<String>, Payload(r): Payload<server_settings::SetVariable>) -> Response {
    meta(app, sid, |mut c, ses, log| async move {
        require_writable(&ses)?;
        r.run(&mut c, &log).await
    })
    .await
}

async fn error_log(State(app): State<App>, Path(sid): Path<String>, Params(q): Params<LimitQuery>) -> Response {
    meta(app, sid, move |mut c, _, _| async move { server_logs::error_log(&mut c, q.limit.unwrap_or(2000)).await }).await
}

async fn innodb(State(app): State<App>, Path(sid): Path<String>) -> Response {
    meta(app, sid, |mut c, _, _| async move { server_logs::innodb_status(&mut c).await }).await
}

#[derive(Deserialize)]
struct KillRequest {
    id: i64,
}

async fn kill(State(app): State<App>, Path(sid): Path<String>, Payload(r): Payload<KillRequest>) -> Response {
    meta(app, sid, move |mut c, ses, log| async move {
        require_writable(&ses)?;
        c.exec(Some(&log), &format!("KILL {}", r.id), &[]).await?;
        Ok(Nothing)
    })
    .await
}
