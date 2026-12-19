//! SQL dumps, as a download or written to a file the user picks.

use super::{Params, run};
use crate::app::App;
use crate::db::Conn;
use crate::dumper::{self, DumpOptions, SqlDumper};
use crate::error::{Error, Result};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::StreamExt;
use regex::Regex;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;
use std::sync::LazyLock;
use tokio::io::{AsyncWrite, AsyncWriteExt, BufWriter};
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;

/// How much of the script is kept in memory while the client (or the disk) is slower than the server.
const CHUNK: usize = 64 * 1024;

pub fn routes() -> Router<App> {
    Router::new().route("/s/{sid}/dump", get(dump))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DumpQuery {
    db: String,
    /// A JSON array: object names may contain commas and edge spaces.
    tables: Option<String>,
    structure: Option<bool>,
    data: Option<bool>,
    drop: Option<bool>,
    create_db: Option<bool>,
    /// The native window (macOS, Linux) asks where to save and the dump is written there, not downloaded.
    to_file: Option<bool>,
}

impl DumpQuery {
    fn only(&self) -> Result<Option<HashSet<String>>> {
        let Some(json) = &self.tables else { return Ok(None) };
        let names: Option<HashSet<String>> = serde_json::from_str(json).map_err(|_| Error::api("Invalid object list."))?;
        Ok(names.filter(|n| !n.is_empty()))
    }

    /// Writes the script to `w`. An error also ends up in it, so an incomplete script can be told from a whole one.
    async fn write<W: AsyncWrite + Unpin + Send>(&self, mut c: Conn, w: W, only: Option<&HashSet<String>>, ct: &CancellationToken) -> Result<()> {
        let mut w = BufWriter::with_capacity(CHUNK, w);
        let options = DumpOptions {
            structure: self.structure.unwrap_or(true),
            data: self.data.unwrap_or(true),
            drop_objects: self.drop.unwrap_or(true),
            create_database: self.create_db.unwrap_or(false),
        };
        let done = SqlDumper { c: &mut c, w: &mut w, options, stop: ct.clone() }.run(&self.db, only).await;
        if let Err(e) = &done
            && !matches!(e, Error::Cancelled)
        {
            let _ = w.write_all(format!("\n-- ERROR: dump aborted: {}\n", dumper::line(&e.to_string())).as_bytes()).await;
        }
        let written = w.flush().await;
        c.close().await; // not back to the pool: its default database was changed
        done?;
        Ok(written?)
    }
}

async fn dump(State(app): State<App>, Path(sid): Path<String>, Params(query): Params<DumpQuery>) -> Response {
    if query.to_file == Some(true) {
        return dump_to_file(app, sid, query).await;
    }
    let ct = CancellationToken::new();
    // Goes with the response's body: when the client stops the download, the dump ends (and its query on the server).
    let cancel_when_dropped = ct.clone().drop_guard();
    let prepare = async {
        let ses = app.connections.get(&sid)?;
        let only = query.only()?;
        Ok::<_, Error>((ses.open_meta(&ct).await?, only))
    };
    let (c, only) = match prepare.await {
        Ok(r) => r,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let disposition = disposition(&query.db);
    let (w, r) = tokio::io::duplex(CHUNK);
    tokio::spawn(async move {
        // The download has started: an error can only be written into the file.
        let _ = query.write(c, w, only.as_ref(), &ct).await;
    });
    let body = Body::from_stream(ReaderStream::with_capacity(r, CHUNK).inspect(move |_| {
        let _ = &cancel_when_dropped;
    }));
    let content_type = HeaderValue::from_static("application/sql; charset=utf-8");
    ([(header::CONTENT_TYPE, content_type), (header::CONTENT_DISPOSITION, disposition)], body).into_response()
}

async fn dump_to_file(app: App, sid: String, query: DumpQuery) -> Response {
    run(|_, ct| async move {
        let ses = app.connections.get(&sid)?;
        let only = query.only()?;
        let Some(path) = app.window.save_dialog("SQL files", ".sql").await? else { return Ok(None) };
        let c = ses.open_meta(&ct).await?;
        let file = tokio::fs::File::create(&path).await?;
        query.write(c, file, only.as_ref(), &ct).await?;
        Ok(Some(json!({ "name": path.file_name().map(|n| n.to_string_lossy()) })))
    })
    .await
}

/// Offers the script as a file named after the database.
fn disposition(db: &str) -> HeaderValue {
    static UNSAFE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\w\-.]+").expect("a valid pattern"));
    let name = format!("{}.sql", UNSAFE.replace_all(db, "_"));
    HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")).unwrap_or(HeaderValue::from_static("attachment"))
}
