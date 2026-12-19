//! Browsing: databases' objects, table metadata and the Data tab.

use super::{Params, meta, require_writable};
use crate::app::App;
use crate::data_gen;
use crate::db::{Conn, q, qq};
use crate::error::{Error, Result};
use crate::read_only_guard;
use crate::sqllog::SqlLog;
use crate::table_meta::{self, ColumnMeta, TableMeta};
use crate::values::{ColumnInfo, kind_of};
use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt::Write;
use std::sync::LazyLock;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/s/{sid}/objects", get(objects))
        .route("/s/{sid}/table", get(table))
        .route("/s/{sid}/relations", get(relations))
        .route("/s/{sid}/datagen", get(data_gen_info))
        .route("/s/{sid}/columns", get(columns))
        .route("/s/{sid}/routines", get(routines))
        .route("/s/{sid}/create", get(create))
        .route("/s/{sid}/data", get(data))
}

#[derive(Deserialize)]
struct DbQuery {
    db: String,
}

#[derive(Deserialize)]
struct TableQuery {
    db: String,
    table: String,
}

async fn objects(State(app): State<App>, Path(sid): Path<String>, Params(DbQuery { db }): Params<DbQuery>) -> Response {
    meta(app, sid, |mut c, _, log| async move {
        let tables = "\
SELECT TABLE_NAME AS name, IF(TABLE_TYPE LIKE '%VIEW%', 'view', 'table') AS type, ENGINE AS engine,
       TABLE_ROWS AS `rows`, DATA_LENGTH + INDEX_LENGTH AS size, CREATE_TIME AS created,
       UPDATE_TIME AS updated, TABLE_COLLATION AS collation, TABLE_COMMENT AS comment
FROM information_schema.TABLES WHERE TABLE_SCHEMA = @p0 ORDER BY TABLE_NAME";
        let mut list = c.rows(Some(&log), tables, &[(&db).into()]).await?;
        // Without the privileges for these, the tables are still listed.
        for sql in [
            "SELECT ROUTINE_NAME AS name, LOWER(ROUTINE_TYPE) AS type, CREATED AS created, LAST_ALTERED AS updated, ROUTINE_COMMENT AS comment FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = @p0 ORDER BY ROUTINE_NAME",
            "SELECT TRIGGER_NAME AS name, 'trigger' AS type, CREATED AS created, CONCAT(ACTION_TIMING, ' ', EVENT_MANIPULATION, ' ON ', EVENT_OBJECT_TABLE) AS comment FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = @p0 ORDER BY TRIGGER_NAME",
            "SELECT EVENT_NAME AS name, 'event' AS type, CREATED AS created, LAST_ALTERED AS updated, EVENT_COMMENT AS comment FROM information_schema.EVENTS WHERE EVENT_SCHEMA = @p0 ORDER BY EVENT_NAME",
        ] {
            match c.rows(Some(&log), sql, &[(&db).into()]).await {
                Ok(rows) => list.extend(rows),
                Err(Error::Db { message, .. }) => {
                    log.add(format!("/* {message} */"));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(list)
    })
    .await
}

async fn table(State(app): State<App>, Path(sid): Path<String>, Params(TableQuery { db, table }): Params<TableQuery>) -> Response {
    meta(app, sid, |mut c, _, log| async move {
        static AUTO_INCREMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bAUTO_INCREMENT=(\d+)").expect("a valid pattern"));
        let log = Some(&log);
        let m = table_meta::load(&mut c, log, &db, &table).await?;
        let (foreign_keys, partitions) = match m.is_view {
            true => (vec![], None),
            false => (
                table_meta::load_foreign_keys(&mut c, log, &db, &table).await?,
                table_meta::load_partitions(&mut c, log, &db, &table).await?,
            ),
        };
        let create = table_meta::show_create(&mut c, log, &db, if m.is_view { "VIEW" } else { "TABLE" }, &table).await?;
        let sql = "SELECT ENGINE AS engine, TABLE_COLLATION AS collation, TABLE_COMMENT AS comment, AUTO_INCREMENT AS autoIncrement, ROW_FORMAT AS rowFormat FROM information_schema.TABLES WHERE TABLE_SCHEMA = @p0 AND TABLE_NAME = @p1";
        let mut options = c.rows(log, sql, &[db.into(), table.into()]).await?.into_iter().next().unwrap_or_default();
        // information_schema caches AUTO_INCREMENT on MySQL 8; SHOW CREATE TABLE is always current.
        let current = create.as_deref().and_then(|c| AUTO_INCREMENT.captures(c)).map(|m| m[1].to_string());
        options.set("autoIncrement", current.or_else(|| if m.is_view { None } else { options.opt("autoIncrement") }));
        Ok(json!({
            "columns": m.columns, "indexes": m.indexes, "foreignKeys": foreign_keys, "partitions": partitions, "create": create,
            "options": options, "isView": m.is_view, "keyColumns": m.key_columns,
        }))
    })
    .await
}

/// Data tab: the table's foreign keys and those pointing at it, to follow from a row to related rows. Not logged.
async fn relations(State(app): State<App>, Path(sid): Path<String>, Params(TableQuery { db, table }): Params<TableQuery>) -> Response {
    meta(app, sid, |mut c, _, _| async move {
        Ok(json!({
            "outgoing": table_meta::load_foreign_keys(&mut c, None, &db, &table).await?,
            "incoming": table_meta::load_referencing_keys(&mut c, None, &db, &table).await?,
        }))
    })
    .await
}

/// Test data generator: the table's columns, keys, parent key samples and key maxima. Not logged.
async fn data_gen_info(State(app): State<App>, Path(sid): Path<String>, Params(TableQuery { db, table }): Params<TableQuery>) -> Response {
    meta(app, sid, |mut c, ses, _| async move {
        require_writable(&ses)?;
        data_gen::info(&mut c, &db, &table).await
    })
    .await
}

async fn columns(State(app): State<App>, Path(sid): Path<String>, Params(TableQuery { db, table }): Params<TableQuery>) -> Response {
    meta(app, sid, |mut c, _, _| async move {
        let rows = c.rows(None, &format!("SHOW COLUMNS FROM {}", qq(&db, &table)), &[]).await?;
        Ok(rows.iter().map(|r| json!({ "name": r.get("Field"), "type": r.get("Type") })).collect::<Vec<_>>())
    })
    .await
}

#[derive(Serialize)]
struct Routine {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    comment: Option<String>,
    returns: Option<String>,
    params: Vec<Value>,
}

/// Parameter hints in the SQL editor: each stored procedure and function with its parameters (and return type).
async fn routines(State(app): State<App>, Path(sid): Path<String>, Params(DbQuery { db }): Params<DbQuery>) -> Response {
    meta(app, sid, |mut c, _, _| async move {
        let sql = "\
SELECT r.ROUTINE_NAME AS name, LOWER(r.ROUTINE_TYPE) AS type, r.ROUTINE_COMMENT AS comment,
       p.ORDINAL_POSITION AS pos, p.PARAMETER_MODE AS mode, p.PARAMETER_NAME AS param, p.DTD_IDENTIFIER AS dtype
FROM information_schema.ROUTINES r
LEFT JOIN information_schema.PARAMETERS p
  ON p.SPECIFIC_SCHEMA = r.ROUTINE_SCHEMA AND p.SPECIFIC_NAME = r.ROUTINE_NAME AND p.ROUTINE_TYPE = r.ROUTINE_TYPE
WHERE r.ROUTINE_SCHEMA = @p0
ORDER BY r.ROUTINE_NAME, r.ROUTINE_TYPE, p.ORDINAL_POSITION";
        let mut list: Vec<Routine> = vec![];
        for r in c.rows(None, sql, &[db.into()]).await? {
            let (name, kind) = (r.str("name"), r.str("type"));
            if list.last().is_none_or(|l| (&l.name, &l.kind) != (&name, &kind)) {
                list.push(Routine { name, kind, comment: r.opt("comment"), returns: None, params: vec![] });
            }
            let Some(routine) = list.last_mut() else { continue };
            match r.get("pos") {
                None => {} // no parameters: one row of NULLs
                Some("0") => routine.returns = r.opt("dtype"),
                Some(_) => routine.params.push(json!({ "mode": r.get("mode"), "name": r.get("param"), "type": r.get("dtype") })),
            }
        }
        Ok(list)
    })
    .await
}

#[derive(Deserialize)]
struct CreateQuery {
    db: String,
    #[serde(rename = "type")]
    object_type: String,
    name: String,
}

async fn create(State(app): State<App>, Path(sid): Path<String>, Params(query): Params<CreateQuery>) -> Response {
    meta(app, sid, |mut c, _, log| async move {
        Ok(json!({ "code": table_meta::show_create(&mut c, Some(&log), &query.db, &query.object_type, &query.name).await? }))
    })
    .await
}

#[derive(Deserialize)]
struct DataQuery {
    db: String,
    table: String,
    offset: Option<i64>,
    limit: Option<i64>,
    order: Option<String>,
    dir: Option<String>,
    /// SQL text.
    #[serde(rename = "where")]
    filter: Option<String>,
    /// A JSON array of column names the grid doesn't show; they are left out of the SELECT list. Key columns are always
    /// read (edits find rows by them), and a table without a unique key is read whole (edits match all columns).
    hide: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TableData {
    columns: Vec<DataColumn>,
    rows: Vec<Vec<Option<String>>>,
    /// Which columns the rows hold, when some were left out.
    fetched: Option<Vec<String>>,
    key_columns: Vec<String>,
    key_source: &'static str,
    estimated_rows: Option<i64>,
    is_view: bool,
}

#[derive(Serialize)]
struct DataColumn {
    name: String,
    kind: &'static str,
    #[serde(rename = "type")]
    type_name: String,
    nullable: bool,
    extra: Option<String>,
    comment: Option<String>,
    generated: bool,
}

impl DataColumn {
    fn new(m: &ColumnMeta, kind: &'static str) -> Self {
        DataColumn {
            name: m.name.clone(),
            kind,
            type_name: m.type_name.clone(),
            nullable: m.nullable,
            extra: m.extra.clone(),
            comment: m.comment.clone(),
            generated: m.is_generated,
        }
    }
}

async fn data(State(app): State<App>, Path(sid): Path<String>, Params(query): Params<DataQuery>) -> Response {
    meta(app, sid, |mut c, ses, log| async move { read_data(&mut c, ses.profile.read_only, &query, &log).await }).await
}

async fn read_data(c: &mut Conn, read_only: bool, query: &DataQuery, log: &SqlLog) -> Result<TableData> {
    let m = table_meta::load(c, None, &query.db, &query.table).await?;
    let wanted = columns_to_read(&m, query.hide.as_deref())?;
    let list = wanted.as_ref().map_or("*".to_string(), |names| names.iter().map(|n| q(n)).collect::<Vec<_>>().join(", "));
    let filter = query.filter.as_deref().filter(|f| !f.trim().is_empty());

    let mut sql = format!("SELECT {list} FROM {}", qq(&query.db, &query.table));
    if let Some(f) = filter {
        let _ = write!(sql, " WHERE ({f}\n)");
    }
    if let Some(order) = query.order.as_deref().filter(|o| m.columns.iter().any(|c| c.name == *o)) {
        let _ = write!(sql, " ORDER BY {} {}", q(order), if query.dir.as_deref() == Some("desc") { "DESC" } else { "ASC" });
    }
    if let Some(limit) = query.limit.filter(|l| *l > 0) {
        let _ = write!(sql, " LIMIT {}, {limit}", query.offset.unwrap_or(0).max(0));
    }
    // The filter is SQL text and metadata connections aren't READ ONLY on the server: "1); DELETE ..." must not get through.
    if read_only
        && filter.is_some()
        && let Some(rejected) = read_only_guard::check(&sql)
    {
        return Err(Error::api(rejected));
    }

    let rs = c.query(Some(log), &sql, &[]).await?;
    let columns = if wanted.is_some() {
        // All of the table's columns, in table order, so the grid can offer the left-out ones.
        let kind = |m: &ColumnMeta| rs.columns.iter().find(|c| same_name(&c.name, &m.name)).map_or_else(|| kind_of(&m.type_name), |c| c.kind);
        m.columns.iter().map(|m| DataColumn::new(m, kind(m))).collect()
    } else {
        let describe = |c: &ColumnInfo| match m.columns.iter().find(|m| same_name(&c.name, &m.name)) {
            Some(m) => DataColumn { name: c.name.clone(), ..DataColumn::new(m, c.kind) },
            None => DataColumn {
                name: c.name.clone(),
                kind: c.kind,
                type_name: c.type_name.to_lowercase(),
                nullable: true,
                extra: None,
                comment: None,
                generated: false,
            },
        };
        rs.columns.iter().map(describe).collect()
    };
    Ok(TableData {
        columns,
        fetched: wanted.map(|_| rs.columns.into_iter().map(|c| c.name).collect()),
        rows: rs.rows,
        key_columns: m.key_columns,
        key_source: m.key_source,
        estimated_rows: m.estimated_rows,
        is_view: m.is_view,
    })
}

/// The columns to select when the grid hides some; `None` for all of them.
fn columns_to_read(m: &TableMeta, hide: Option<&str>) -> Result<Option<Vec<String>>> {
    let Some(hide) = hide.filter(|h| !h.trim().is_empty()) else { return Ok(None) };
    let names: Option<Vec<String>> = serde_json::from_str(hide).map_err(|_| Error::api("Invalid column list."))?;
    let hidden: HashSet<String> = names.unwrap_or_default().iter().map(|n| n.to_lowercase()).collect();
    if !m.is_view && m.key_source == "none" {
        return Ok(None);
    }
    let is_key = |name: &str| m.key_columns.iter().any(|k| same_name(k, name));
    let shown = m.columns.iter().map(|c| &c.name).filter(|n| !hidden.contains(&n.to_lowercase()) || is_key(n));
    let shown: Vec<String> = shown.cloned().collect();
    Ok((!shown.is_empty() && shown.len() < m.columns.len()).then_some(shown))
}

/// Column names are compared without case.
fn same_name(a: &str, b: &str) -> bool {
    a == b || a.to_lowercase() == b.to_lowercase()
}
