//! Writing and explaining SQL with the user's Claude Code.

use super::{Params, Payload, run};
use crate::app::App;
use crate::claude_cli::{self, ExplainRequest, MAX_PLAN_TABLES, SqlRequest};
use crate::error::Error;
use crate::table_meta;
use crate::util::plural;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use serde::Deserialize;
use std::collections::HashSet;

pub fn routes() -> Router<App> {
    Router::new().route("/claude/status", get(status)).route("/s/{sid}/claude/sql", post(write_sql)).route("/s/{sid}/claude/explain", post(explain))
}

#[derive(Deserialize)]
struct StatusQuery {
    path: Option<String>,
}

async fn status(Params(q): Params<StatusQuery>) -> Response {
    run(|_, ct| async move { claude_cli::status(q.path.as_deref(), &ct).await }).await
}

/// Claude Code writes SQL from a description; the schema is read on a metadata connection (not logged).
async fn write_sql(State(app): State<App>, Path(sid): Path<String>, Payload(req): Payload<SqlRequest>) -> Response {
    run(|log, ct| async move {
        if req.prompt.trim().is_empty() {
            return Err(Error::api("Describe the query you want first."));
        }
        let ses = app.connections.get(&sid)?;
        let database = req.database.as_deref().filter(|d| !d.is_empty());
        let mut c = ses.open_meta(&ct).await?;
        let version = c.server_version().to_string();
        let schema = match database {
            Some(db) if req.schema => Some((db, claude_cli::schema(&mut c, db).await?)),
            _ => None,
        };
        drop(c); // back to the pool before Claude starts thinking, which can take a minute
        let text = schema.as_ref().map(|(_, (text, _))| text.as_str());
        let prompt = claude_cli::build_prompt(&req.prompt, &version, database, text, req.sql.as_deref(), ses.profile.read_only);
        let with_schema =
            schema.as_ref().map(|(db, (_, n))| format!(" with the schema of {db} ({n} table{})", plural(*n as i64))).unwrap_or_default();
        let with_sql = if req.sql.as_deref().unwrap_or_default().trim().is_empty() { "" } else { " and the editor's SQL" };
        log.add(format!("/* Asking Claude Code for SQL{with_schema}{with_sql} */"));
        claude_cli::ask(&req, &prompt, &ct).await
    })
    .await
}

/// Claude Code explains a failed statement or a query plan. Sent: the statement, the error or plan, and table
/// definitions (names, types, indexes) – never row data. Nothing is run.
async fn explain(State(app): State<App>, Path(sid): Path<String>, Payload(req): Payload<ExplainRequest>) -> Response {
    run(|log, ct| async move {
        if req.sql.trim().is_empty() {
            return Err(Error::api("There is no statement to explain."));
        }
        if !matches!(req.kind.as_str(), "error" | "plan") {
            return Err(Error::api("Unknown kind of explanation."));
        }
        let is_plan = req.kind == "plan";
        let ses = app.connections.get(&sid)?;
        let database = req.database.as_deref().filter(|d| !d.is_empty());
        let mut c = ses.open_meta(&ct).await?;
        let version = c.server_version().to_string();
        let mut schema = None;
        let mut creates = vec![];
        if let Some(db) = database.filter(|_| req.schema && !is_plan) {
            schema = Some(claude_cli::schema(&mut c, db).await?.0);
        }
        if req.schema && is_plan {
            let mut seen = HashSet::new();
            let different = |t: &&claude_cli::TableRef| seen.insert((t.db.as_deref().or(database).map(str::to_lowercase), t.table.to_lowercase()));
            for t in req.tables.iter().flatten().filter(different).take(MAX_PLAN_TABLES) {
                let Some(db) = t.db.as_deref().filter(|d| !d.is_empty()).or(database) else { continue };
                if t.table.is_empty() {
                    continue;
                }
                // Derived tables and the like (<derived2>) have no definition; a table that's gone is skipped.
                match table_meta::show_create(&mut c, None, db, "TABLE", &t.table).await {
                    Ok(Some(create)) => creates.push((format!("{db}.{}", t.table), create)),
                    Ok(None) | Err(Error::Db { .. } | Error::Api(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        drop(c);
        let prompt = claude_cli::build_explain_prompt(&req, &version, schema.as_deref(), &creates, ses.profile.read_only);
        let with = match (creates.len(), &schema) {
            (0, Some(_)) => format!(" with the schema of {}", database.unwrap_or_default()),
            (0, None) => String::new(),
            (n, _) => format!(" with the definitions of {n} table{}", plural(n as i64)),
        };
        log.add(format!("/* Asking Claude Code to explain {}{with} */", if is_plan { "the plan" } else { "the error" }));
        claude_cli::explain(&req, &prompt, &ct).await
    })
    .await
}
