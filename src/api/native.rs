//! The native window's file dialogs (macOS and Linux web views have none for the page).

use super::{Payload, run};
use crate::app::App;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;
use tokio_util::io::ReaderStream;

pub fn routes() -> Router<App> {
    Router::new().route("/native/open", post(open)).route("/native/file/{id}", get(file)).route("/native/save", post(save))
}

#[derive(Deserialize)]
struct OpenRequest {
    accept: Option<String>,
    #[serde(default)]
    multiple: bool,
}

async fn open(State(app): State<App>, Payload(r): Payload<OpenRequest>) -> Response {
    run(|_, _| async move { app.window.open_dialog(r.accept.as_deref().unwrap_or_default(), r.multiple).await }).await
}

/// A file chosen in the dialog, by its id and only once.
async fn file(State(app): State<App>, Path(id): Path<String>) -> Response {
    let Some(path) = app.window.take_picked(&id) else { return StatusCode::NOT_FOUND.into_response() };
    let Ok(file) = tokio::fs::File::open(&path).await else { return StatusCode::NOT_FOUND.into_response() };
    let length = file.metadata().await.ok().map(|m| m.len());
    let body = Body::from_stream(ReaderStream::with_capacity(file, 64 * 1024));
    let mut res = ([(header::CONTENT_TYPE, "application/octet-stream")], body).into_response();
    if let Some(length) = length {
        res.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    }
    res
}

#[derive(Deserialize)]
struct SaveRequest {
    description: Option<String>,
    ext: Option<String>,
    text: Option<String>,
}

async fn save(State(app): State<App>, Payload(r): Payload<SaveRequest>) -> Response {
    run(|_, _| async move {
        let path = app.window.save_dialog(r.description.as_deref().unwrap_or("Files"), r.ext.as_deref().unwrap_or_default()).await?;
        let Some(path) = path else { return Ok(None) };
        tokio::fs::write(&path, r.text.unwrap_or_default()).await?;
        Ok(Some(json!({ "name": path.file_name().map(|n| n.to_string_lossy()) })))
    })
    .await
}
