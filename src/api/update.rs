//! The version and self-update.

use super::{Params, run, run_sync};
use crate::app::App;
use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/version", get(version))
        .route("/update/check", post(check))
        .route("/update/notes", get(notes))
        .route("/update/download", post(download))
        .route("/update/status", get(status))
        .route("/update/install", post(install))
}

async fn version(State(app): State<App>) -> Response {
    run_sync(move || Ok(app.updater.version())).await
}

async fn check(State(app): State<App>) -> Response {
    run(|_, _| async move { app.updater.check().await }).await
}

#[derive(Deserialize)]
struct NotesQuery {
    since: Option<String>,
}

async fn notes(State(app): State<App>, Params(q): Params<NotesQuery>) -> Response {
    run(|_, _| async move { app.updater.notes(q.since.as_deref()).await }).await
}

async fn download(State(app): State<App>) -> Response {
    run_sync(move || app.updater.start_download()).await
}

async fn status(State(app): State<App>) -> Response {
    run_sync(move || Ok(app.updater.status())).await
}

async fn install(State(app): State<App>) -> Response {
    run_sync(move || {
        let version = app.updater.install_and_restart(&app.opts, app.port, &app.stopping)?;
        Ok(json!({ "version": version, "restarting": true }))
    })
    .await
}
