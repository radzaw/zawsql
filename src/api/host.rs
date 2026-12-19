//! Application-wide requests: windows, UI state, saved sessions, connecting.

use super::{Nothing, Params, Payload, meta, run, run_sync};
use crate::app::App;
use crate::connections;
use crate::error::{Error, Result};
use crate::sessions::{SessionProfile, SessionStore};
use crate::ssh::SshTunnel;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{delete, get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/ping", post(ping))
        .route("/bye", post(bye))
        .route("/exit", post(exit))
        .route("/state", get(load_state).put(save_state))
        .route("/library", get(load_library).put(save_library))
        .route("/sessions", get(list_sessions).post(save_session))
        .route("/sessions/{id}", delete(delete_session))
        .route("/sessions/{id}/hostkey", post(set_host_key))
        .route("/connect", post(connect))
        .route("/test", post(test_connection))
        .route("/s/{sid}/disconnect", post(disconnect))
        .route("/s/{sid}/info", get(info))
        .route("/s/{sid}/databases", get(databases))
}

#[derive(Deserialize)]
struct PageQuery {
    #[serde(default)]
    page: String,
}

async fn ping(State(app): State<App>, Params(q): Params<PageQuery>) -> StatusCode {
    app.heartbeat.ping(&q.page);
    StatusCode::OK
}

async fn bye(State(app): State<App>, Params(q): Params<PageQuery>) -> StatusCode {
    app.heartbeat.bye(&q.page);
    StatusCode::OK
}

async fn exit(State(app): State<App>) -> Response {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await; // the answer gets out first
        app.stopping.cancel();
    });
    run_sync(|| Ok(Nothing)).await
}

async fn load_state(State(app): State<App>) -> Response {
    run_sync(move || Ok(app.store.load_state())).await
}

async fn save_state(State(app): State<App>, Payload(state): Payload<Value>) -> Response {
    run_sync(move || app.store.save_state(&state)).await
}

async fn load_library(State(app): State<App>) -> Response {
    run_sync(move || Ok(app.store.load_library())).await
}

async fn save_library(State(app): State<App>, Payload(library): Payload<Value>) -> Response {
    run_sync(move || Ok(json!({ "revision": app.store.save_library(library)? }))).await
}

async fn list_sessions(State(app): State<App>) -> Response {
    run_sync(move || Ok(app.store.list())).await
}

async fn save_session(State(app): State<App>, Payload(p): Payload<SessionProfile>) -> Response {
    run_sync(move || app.store.save(p)).await
}

async fn delete_session(State(app): State<App>, Path(id): Path<String>) -> Response {
    run_sync(move || app.store.delete(&id)).await
}

#[derive(Deserialize)]
struct HostKeyRequest {
    fingerprint: Option<String>,
}

async fn set_host_key(State(app): State<App>, Path(id): Path<String>, Payload(r): Payload<HostKeyRequest>) -> Response {
    run_sync(move || {
        if r.fingerprint.as_deref().is_some_and(|f| !f.starts_with("SHA256:")) {
            return Err(Error::api("Invalid host key fingerprint."));
        }
        app.store.set_ssh_host_key(&id, r.fingerprint)
    })
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectRequest {
    session_id: Option<String>,
    profile: Option<SessionProfile>,
    password: Option<String>,
    ssh_secret: Option<String>,
}

/// The profile to connect with, its password and SSH secret: what the request carries, else what is saved.
fn resolve(r: ConnectRequest, store: &SessionStore) -> Result<(SessionProfile, String, Option<String>)> {
    let saved = || store.get(r.session_id.as_deref()?);
    let mut p = r.profile.or_else(saved).ok_or_else(|| Error::api("Session not found."))?;
    let id = p.id.clone();
    let password = r.password.or_else(|| p.password.clone()).or_else(|| store.get_password(id.as_deref()?)).unwrap_or_default();
    let typed_secret = p.ssh_secret.clone().filter(|s| !s.is_empty());
    let ssh_secret = r.ssh_secret.or(typed_secret).or_else(|| store.get_ssh_secret(id.as_deref()?));
    // An unsaved profile (connection test) may not carry the host key the user trusted earlier.
    if p.ssh_host_key.is_none() {
        p.ssh_host_key = id.and_then(|id| store.get(&id)?.ssh_host_key);
    }
    Ok((p, password, ssh_secret))
}

async fn connect(State(app): State<App>, Payload(r): Payload<ConnectRequest>) -> Response {
    run(|log, ct| async move {
        let (p, password, ssh_secret) = resolve(r, &app.store)?;
        let s = app.connections.connect(p, &password, ssh_secret.as_deref(), &log, &ct).await?;
        connections::info(&s, &log, &ct).await
    })
    .await
}

async fn test_connection(State(app): State<App>, Payload(r): Payload<ConnectRequest>) -> Response {
    run(|log, ct| async move {
        let (p, password, ssh_secret) = resolve(r, &app.store)?;
        let tunnel = if p.ssh_enabled { Some(SshTunnel::open(&p, ssh_secret.as_deref(), &log).await?) } else { None };
        let through = if tunnel.is_some() { " through SSH" } else { "" };
        log.add(format!("/* Testing connection to {}:{}{through} as {} */", p.host, p.port, p.user));
        let opened = connections::open_single(&p, &password, tunnel.as_ref().map(|t| t.local_port()), &ct).await;
        let result = match opened {
            Ok(c) => {
                let version = c.server_version().to_string();
                c.close().await;
                Ok(json!({ "version": version, "ssh": tunnel.is_some() }))
            }
            Err(e) => Err(e),
        };
        if let Some(t) = &tunnel {
            t.close().await;
        }
        result
    })
    .await
}

async fn disconnect(State(app): State<App>, Path(sid): Path<String>) -> Response {
    run(|_, _| async move {
        app.connections.disconnect(&sid).await;
        Ok(Nothing)
    })
    .await
}

async fn info(State(app): State<App>, Path(sid): Path<String>) -> Response {
    run(|log, ct| async move { connections::info(&*app.connections.get(&sid)?, &log, &ct).await }).await
}

async fn databases(State(app): State<App>, Path(sid): Path<String>) -> Response {
    meta(app, sid, |mut c, ses, log| async move {
        let mut dbs = c.column(Some(&log), "SHOW DATABASES", &[]).await?;
        let wanted: Vec<String> =
            ses.profile.databases.iter().flat_map(|d| d.split([';', ','])).map(|d| d.trim().to_lowercase()).filter(|d| !d.is_empty()).collect();
        if !wanted.is_empty() {
            dbs.retain(|d| wanted.contains(&d.to_lowercase()));
        }
        Ok(dbs)
    })
    .await
}
