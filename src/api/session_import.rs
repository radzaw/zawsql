//! Importing saved sessions from other tools: where they are, reading them, saving the picked ones.

use super::{Payload, run_sync};
use crate::app::App;
use crate::session_import::{self, ReadRequest, SaveRequest};
use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{get, post};

pub fn routes() -> Router<App> {
    Router::new()
        .route("/sessions/import/sources", get(sources))
        .route("/sessions/import/read", post(read))
        .route("/sessions/import/save", post(save))
}

async fn sources() -> Response {
    run_sync(|| Ok(session_import::detect())).await
}

async fn read(State(app): State<App>, Payload(r): Payload<ReadRequest>) -> Response {
    run_sync(move || session_import::read(&r, &app.store)).await
}

async fn save(State(app): State<App>, Payload(r): Payload<SaveRequest>) -> Response {
    run_sync(move || session_import::save(&r, &app.store)).await
}
