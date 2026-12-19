//! CSV / Excel import: uploading a file, previewing it and running the import step by step.

use super::{Nothing, Params, Payload, run, run_sync};
use crate::app::App;
use crate::error::Error;
use crate::importer::{self, ENCODINGS, ImportStart, PreviewRequest};
use crate::util;
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use axum::routing::{delete, post};
use serde::Deserialize;
use serde_json::json;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/import/upload", post(upload))
        .route("/import/preview", post(preview))
        .route("/import/{id}", delete(delete_file))
        .route("/s/{sid}/import/start", post(start))
        .route("/s/{sid}/import/step", post(step))
        .route("/s/{sid}/import/cancel", post(cancel))
}

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
}

/// The body is the file. It isn't read through an extractor, so the usual size limit doesn't apply: the store has its own.
async fn upload(State(app): State<App>, Params(q): Params<UploadQuery>, req: Request) -> Response {
    run(|_, ct| async move {
        let f = app.imports.save(req.into_body().into_data_stream(), &q.name, &ct).await?;
        Ok(json!({ "id": f.id, "name": f.name, "kind": f.kind.name(), "size": f.size, "encodings": ENCODINGS }))
    })
    .await
}

async fn preview(State(app): State<App>, Payload(r): Payload<PreviewRequest>) -> Response {
    run(|_, _| async move {
        let file = app.imports.file(&r.file_id)?;
        let read = tokio::task::spawn_blocking(move || importer::preview(&file, &r));
        read.await.map_err(|_| Error::api("The file could not be read."))?
    })
    .await
}

async fn delete_file(State(app): State<App>, Path(id): Path<String>) -> Response {
    run_sync(move || {
        app.imports.delete_file(&id);
        Ok(Nothing)
    })
    .await
}

async fn start(State(app): State<App>, Path(sid): Path<String>, Payload(r): Payload<ImportStart>) -> Response {
    run(|log, ct| async move {
        let ses = app.connections.get(&sid)?;
        importer::start(&app.imports, &ses, r, &log, &ct).await
    })
    .await
}

fn default_rows() -> i32 {
    5000
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StepRequest {
    job_id: String,
    #[serde(default = "default_rows", deserialize_with = "util::lenient::number")]
    rows: i32,
}

async fn step(State(app): State<App>, Path(sid): Path<String>, Payload(r): Payload<StepRequest>) -> Response {
    run(|log, ct| async move {
        let job = app.imports.job(&sid, &r.job_id)?;
        let result = job.step(r.rows, &log, &ct).await;
        if result.as_ref().map_or(true, |r| r.done) {
            app.imports.remove_job(&job.id).await; // rolls back an open transaction
        }
        result
    })
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobRequest {
    job_id: String,
}

async fn cancel(State(app): State<App>, Path(sid): Path<String>, Payload(r): Payload<JobRequest>) -> Response {
    run(|log, _| async move {
        let job = app.imports.job(&sid, &r.job_id)?;
        app.imports.remove_job(&job.id).await;
        log.add("/* Import cancelled */");
        Ok(Nothing)
    })
    .await
}
