//! The HTTP API the UI calls. Every response is an envelope: `{ok, data, error, code, log, logTimes, logMs}`.

mod browse;
mod claude;
mod dump;
mod host;
mod import;
mod native;
mod query;
mod server;
mod session_import;
mod update;

use crate::app::App;
use crate::connections::DbSession;
use crate::db::Conn;
use crate::error::{Error, Result};
use crate::sqllog::SqlLog;
use axum::Router;
use axum::body::Body;
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::de::DeserializeOwned;
use serde::{Serialize, Serializer};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Error code for an SSH host key the user hasn't trusted yet; data carries the fingerprint.
pub const SSH_HOST_KEY_UNKNOWN: i32 = 9001;
/// Error code: the library was saved by another window since it was loaded.
pub const LIBRARY_CONFLICT: i32 = 9002;

/// The routes below /api.
pub fn routes() -> Router<App> {
    Router::new()
        .merge(host::routes())
        .merge(browse::routes())
        .merge(query::routes())
        .merge(dump::routes())
        .merge(server::routes())
        .merge(import::routes())
        .merge(session_import::routes())
        .merge(claude::routes())
        .merge(native::routes())
        .merge(update::routes())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<T> {
    ok: bool,
    data: T,
    error: Option<String>,
    code: Option<i32>,
    log: Vec<String>,
    /// When each log line was logged (Unix ms), shown as timestamps in the SQL log.
    log_times: Vec<i64>,
    /// How long each statement took (ms), null for comments; the SQL log marks slow ones.
    log_ms: Vec<Option<f64>>,
}

/// Runs a request's work and wraps the outcome in the envelope. `body` gets the SQL log and a token that is
/// cancelled when the client goes away. The work runs in a task of its own, so it always ends in an orderly way
/// (a running statement is killed on the server, locks are released) instead of being dropped halfway.
pub async fn run<T, F, Fut>(body: F) -> Response
where
    T: Serialize + Send + 'static,
    F: FnOnce(SqlLog, CancellationToken) -> Fut,
    Fut: Future<Output = Result<T>> + Send + 'static,
{
    let log = SqlLog::new();
    let ct = CancellationToken::new();
    let _cancel_when_dropped = ct.clone().drop_guard();
    let work = body(log.clone(), ct);
    let task = tokio::spawn(async move {
        match work.await {
            Ok(data) => envelope(true, data, None, None, &log),
            Err(e) => {
                let (code, data) = match &e {
                    Error::Db { code, message } => {
                        log.add(format!("/* SQL Error ({code}): {message} */"));
                        (Some(*code), Value::Null)
                    }
                    Error::SshHostKeyUnknown { host, port, fingerprint } => {
                        log.add(format!("/* {e} Fingerprint: {fingerprint} */"));
                        (Some(SSH_HOST_KEY_UNKNOWN), json!({"host": host, "port": port, "fingerprint": fingerprint}))
                    }
                    Error::LibraryConflict => (Some(LIBRARY_CONFLICT), Value::Null),
                    Error::Api(_) | Error::Cancelled => (None, Value::Null),
                };
                envelope(false, data, Some(e.to_string()), code, &log)
            }
        }
    });
    let json = match task.await {
        Ok(json) => json,
        Err(_) => envelope(false, Value::Null, Some("Internal error: the request failed unexpectedly.".into()), None, &SqlLog::new()),
    };
    ([(header::CONTENT_TYPE, "application/json; charset=utf-8")], Body::from(json)).into_response()
}

fn envelope<T: Serialize>(ok: bool, data: T, error: Option<String>, code: Option<i32>, log: &SqlLog) -> Vec<u8> {
    let lines = log.snapshot();
    let log_times = lines.iter().map(|l| l.time).collect();
    let log_ms = lines.iter().map(|l| l.ms).collect();
    let log = lines.into_iter().map(|l| l.sql).collect();
    serde_json::to_vec(&Envelope { ok, data, error, code, log, log_times, log_ms }).expect("API data serializes")
}

/// Like [`run`], for work that neither waits nor logs SQL.
pub async fn run_sync<T: Serialize + Send + 'static>(body: impl FnOnce() -> Result<T> + Send + 'static) -> Response {
    run(|_, _| async move { body() }).await
}

/// Runs a request on a fresh pooled metadata connection of the given session.
pub async fn meta<T, F, Fut>(app: App, sid: String, body: F) -> Response
where
    T: Serialize + Send + 'static,
    F: FnOnce(Conn, Arc<DbSession>, SqlLog) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T>> + Send + 'static,
{
    run(move |log, ct| async move {
        let ses = app.connections.get(&sid)?;
        let c = ses.open_meta(&ct).await?;
        body(c, ses, log).await
    })
    .await
}

/// Fails in read-only sessions, for requests that change something.
pub fn require_writable(ses: &DbSession) -> Result<()> {
    if ses.profile.read_only {
        return Err(Error::api("This session is in read-only mode; changes are not allowed."));
    }
    Ok(())
}

/// The request body as JSON (whatever its content type); 400 when it doesn't fit.
pub struct Payload<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Payload<T> {
    type Rejection = Response;
    async fn from_request(req: Request, state: &S) -> Result<Self, Response> {
        let bytes = bytes::Bytes::from_request(req, state).await.map_err(IntoResponse::into_response)?;
        serde_json::from_slice(&bytes).map(Payload).map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid request: {e}")).into_response())
    }
}

/// The query string's parameters as a struct; 400 when a required one is missing. Empty values count as missing
/// for optional fields that aren't strings.
pub struct Params<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequestParts<S> for Params<T> {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Response> {
        let axum::extract::Query(v) = axum::extract::Query::<T>::from_request_parts(parts, state).await.map_err(IntoResponse::into_response)?;
        Ok(Params(v))
    }
}

/// Serializes as null: the data of requests that return nothing.
#[derive(Clone, Copy)]
pub struct Nothing;

impl Serialize for Nothing {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_unit()
    }
}
