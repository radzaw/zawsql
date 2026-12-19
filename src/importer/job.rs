//! Running imports: preparing the target, then inserting rows in batches.

use super::convert::{Category, create_table_sql, literal, regex};
use super::{ImportFile, ImportStart, ImportStore, Row, SourceOptions, SourceReader};
use crate::connections::DbSession;
use crate::db::{Conn, q, qq};
use crate::error::{Error, Result};
use crate::sqllog::SqlLog;
use crate::table_meta;
use crate::util::{self, contains_ignore_case, cut_utf16, fold_case, thousands};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::task::block_in_place;
use tokio_util::sync::CancellationToken;

/// The size of one INSERT.
const BATCH_ROWS: usize = 500;
const BATCH_BYTES: usize = 1_000_000;
/// Errors reported per step.
const MAX_ERRORS: usize = 100;
/// ER_LOCK_DEADLOCK
const DEADLOCK: i32 = 1213;

/// How rows become an INSERT statement.
struct InsertSql {
    options: ImportStart,
    categories: Vec<Category>,
    head: String,
    tail: String,
    /// The import session's sql_mode has NO_BACKSLASH_ESCAPES: values are quoted without backslash escapes.
    no_backslash_escapes: bool,
}

impl InsertSql {
    fn tuple(&self, row: &Row) -> String {
        let mut sql = String::from("(");
        for (i, (m, category)) in self.options.mapping.iter().zip(&self.categories).enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            let cell = usize::try_from(m.source).ok().and_then(|s| row.get(s)?.as_deref());
            sql.push_str(&literal(cell, *category, &self.options, self.no_backslash_escapes));
        }
        sql.push(')');
        sql
    }

    fn statement<'a>(&self, tuples: impl Iterator<Item = &'a str>) -> String {
        let mut sql = self.head.clone();
        for (i, t) in tuples.enumerate() {
            if i > 0 {
                sql.push_str(",\n");
            }
            sql.push_str(t);
        }
        sql + &self.tail
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepResult {
    pub processed: u64,
    pub total: u64,
    pub affected: u64,
    pub warnings: u64,
    pub error_count: u64,
    /// The errors of this step.
    pub errors: Vec<Value>,
    /// The first warnings since the last step.
    pub warning_samples: Vec<Value>,
    pub done: bool,
    pub failed: bool,
    pub rolled_back: bool,
}

/// A running import: its own connection (and transaction), the open file and counters.
pub struct ImportJob {
    pub id: String,
    pub sid: String,
    last_used: Mutex<Instant>,
    /// Held by the step that is running; `None` once the job was closed.
    work: tokio::sync::Mutex<Option<Work>>,
}

struct Work {
    conn: Conn,
    source: SourceReader,
    insert: InsertSql,
    total: u64,
    processed: u64,
    affected: u64,
    warnings: u64,
    error_count: u64,
    warning_samples: Vec<Value>,
    in_transaction: bool,
    done: bool,
}

/// Rows read and converted, with their record numbers in the file.
type Batch = Vec<(u64, String)>;

impl ImportJob {
    /// How long ago the last step began; zero while one is running.
    pub fn idle_for(&self) -> Duration {
        if self.work.try_lock().is_err() {
            return Duration::ZERO;
        }
        self.last_used.lock().unwrap_or_else(|e| e.into_inner()).elapsed()
    }

    /// Imports up to `max_rows` more rows.
    pub async fn step(&self, max_rows: i32, log: &SqlLog, ct: &CancellationToken) -> Result<StepResult> {
        let Ok(mut guard) = self.work.try_lock() else { return Err(Error::api("The import is busy.")) };
        *self.last_used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        let work = guard.as_mut().ok_or_else(|| Error::api("This import is no longer running."))?;
        work.conn.bind(ct.clone());
        work.step(max_rows.clamp(1, 100_000) as usize, log).await
    }

    /// Waits for a running step (a cancelled request stops it), rolls back and lets go of file and connection.
    pub async fn close(&self) {
        let Ok(mut guard) = tokio::time::timeout(Duration::from_secs(30), self.work.lock()).await else {
            return; // dropped when that step ends; the connection is reset then, which rolls back too
        };
        let Some(mut work) = guard.take() else { return };
        if work.in_transaction && work.conn.is_open() {
            work.conn.bind(CancellationToken::new());
            work.conn.timeout = Some(Duration::from_secs(30));
            let _ = work.conn.exec(None, "ROLLBACK", &[]).await;
        }
    }
}

impl Work {
    async fn step(&mut self, max_rows: usize, log: &SqlLog) -> Result<StepResult> {
        if self.done {
            return Err(Error::api("This import has finished."));
        }
        let mut errors = vec![];
        let mut left = max_rows;
        // Only the import's first statement is logged.
        let mut first_log = (self.processed == 0).then_some(log);
        let mut failed = false;
        let mut at_end = false;
        while left > 0 && !at_end && !failed {
            let batch;
            (batch, at_end) = block_in_place(|| self.read_batch(left))?;
            left -= batch.len();
            if !batch.is_empty() {
                failed = !self.flush(&batch, &mut errors, first_log.take()).await?;
            }
        }
        let mut rolled_back = false;
        if failed || at_end {
            self.done = true;
            if self.in_transaction {
                self.conn.exec(Some(log), if failed { "ROLLBACK" } else { "COMMIT" }, &[]).await?;
                self.in_transaction = false;
                rolled_back = failed;
            }
            log.add(format!(
                "/* Import {}: {} rows read, {} affected, {} errors, {} warnings */",
                if failed { "stopped" } else { "finished" },
                thousands(self.processed),
                thousands(self.affected),
                thousands(self.error_count),
                thousands(self.warnings)
            ));
        }
        Ok(StepResult {
            processed: self.processed,
            total: self.total,
            affected: self.affected,
            warnings: self.warnings,
            error_count: self.error_count,
            errors,
            warning_samples: std::mem::take(&mut self.warning_samples),
            done: self.done,
            failed,
            rolled_back,
        })
    }

    /// Reads the rows of the next statement, and whether the file ended.
    fn read_batch(&mut self, max_rows: usize) -> Result<(Batch, bool)> {
        let mut batch = vec![];
        let mut size = 0;
        while batch.len() < max_rows.min(BATCH_ROWS) && size < BATCH_BYTES {
            let Some(row) = self.source.next()? else { return Ok((batch, true)) };
            self.processed += 1;
            let tuple = self.insert.tuple(&row);
            size += tuple.len();
            batch.push((self.source.row_number, tuple));
        }
        Ok((batch, false))
    }

    /// Inserts a batch; false when the import has to stop because of an error.
    async fn flush(&mut self, batch: &Batch, errors: &mut Vec<Value>, log: Option<&SqlLog>) -> Result<bool> {
        let sql = self.insert.statement(batch.iter().map(|(_, t)| t.as_str()));
        let line = log.map(|l| {
            let shown = cut_utf16(&sql, 2000);
            let note = format!("\n/* … {} rows per statement; further statements are not logged */", batch.len());
            (l, l.add(if shown.len() < sql.len() { format!("{shown}{note}") } else { sql.clone() }))
        });
        let first_row = batch.first().map_or(0, |(row, _)| *row);
        match self.insert(&sql, first_row).await {
            Ok(()) => {
                if let Some((l, n)) = line {
                    l.finish(n);
                }
                return Ok(true);
            }
            Err(e) if !e.is_db() || !self.conn.is_open() => return Err(e),
            Err(e) if self.transaction_lost(&e, first_row, errors) => return Ok(false),
            Err(_) => {}
        }
        // Find the rows that fail, one at a time.
        for (row, tuple) in batch {
            let sql = self.insert.statement(std::iter::once(tuple.as_str()));
            let Err(e) = self.insert(&sql, *row).await else { continue };
            if !e.is_db() || !self.conn.is_open() {
                return Err(e);
            }
            if self.transaction_lost(&e, *row, errors) {
                return Ok(false);
            }
            self.error_count += 1;
            if errors.len() < MAX_ERRORS {
                errors.push(json!({ "row": row, "message": e.to_string(), "code": e.db_code() }));
            }
            if self.insert.options.stop_on_error {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// A deadlock makes the server roll back the whole transaction and end it: carrying on would commit the rest
    /// row by row, without what was imported before. The import stops instead (and reports the rollback).
    fn transaction_lost(&mut self, e: &Error, row: u64, errors: &mut Vec<Value>) -> bool {
        if !self.in_transaction || e.db_code() != Some(DEADLOCK) {
            return false;
        }
        self.error_count += 1;
        errors.push(json!({ "row": row, "message": format!("{e} The server rolled back the import's transaction."), "code": DEADLOCK }));
        true
    }

    async fn insert(&mut self, sql: &str, first_row: u64) -> Result<()> {
        self.affected += self.conn.run(sql, 0, None, &mut |_| {}).await?.affected;
        // Not SELECT @@warning_count: on MySQL that clears the list SHOW WARNINGS reads.
        let count = self.conn.scalar(None, "SHOW COUNT(*) WARNINGS", &[]).await?;
        let count = count.and_then(|n| n.parse().ok()).unwrap_or(0u64);
        if count == 0 {
            return Ok(());
        }
        self.warnings += count;
        if self.warning_samples.len() < 10 {
            for r in self.conn.rows(None, "SHOW WARNINGS LIMIT 5", &[]).await? {
                self.warning_samples.push(json!({ "row": first_row, "message": r.get("Message"), "code": r.get("Code") }));
            }
        }
        Ok(())
    }
}

fn count_rows(file: &ImportFile, o: &SourceOptions, ct: &CancellationToken) -> Result<u64> {
    let mut src = SourceReader::open(file, o)?;
    let mut n = 0u64;
    while src.next()?.is_some() {
        n += 1;
        if n.is_multiple_of(4096) && ct.is_cancelled() {
            return Err(Error::Cancelled);
        }
    }
    Ok(n)
}

/// Validates the request and prepares the target (CREATE TABLE, emptying it, transaction). With `dry_run` only the
/// SQL is returned; otherwise a job is registered that [`ImportJob::step`] then runs.
pub async fn start(store: &ImportStore, ses: &DbSession, req: ImportStart, log: &SqlLog, ct: &CancellationToken) -> Result<Value> {
    let fail = |message: String| Err(Error::Api(message));
    if ses.profile.read_only {
        return fail("This session is in read-only mode; importing is not allowed.".into());
    }
    let file = store.file(&req.file_id)?;
    let (db, table) = (req.db.clone(), req.table.clone());
    if db.trim().is_empty() || table.trim().is_empty() {
        return fail("Choose a database and a table.".into());
    }
    if req.mapping.is_empty() {
        return fail("Map at least one file column to a table column.".into());
    }
    let verb = match req.mode.as_str() {
        "insert" | "update" => "INSERT",
        "ignore" => "INSERT IGNORE",
        "replace" => "REPLACE",
        other => return fail(format!("Unknown import mode: {other}")),
    };
    let mapped: Vec<String> = req.mapping.iter().map(|m| fold_case(&m.column)).collect();
    if let Some((_, m)) = req.mapping.iter().enumerate().find(|(i, _)| mapped.iter().skip(i + 1).any(|other| *other == mapped[*i])) {
        return fail(format!("Column \"{}\" is mapped twice.", m.column));
    }

    let mut c = ses.open_meta(ct).await?;
    let mut create_sql = None;
    let columns: Vec<(String, String)> = if let Some(create) = &req.create {
        create_sql = Some(create_table_sql(&db, &table, create, req.add_id)?);
        let sql = "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = @p0 AND TABLE_NAME = @p1";
        if c.scalar(None, sql, &[(&db).into(), (&table).into()]).await?.as_deref() != Some("0") {
            return fail(format!("Table {db}.{table} already exists. Choose another name, or import into the existing table."));
        }
        create.iter().map(|c| (c.name.trim().to_string(), c.type_name.trim().to_string())).collect()
    } else {
        let meta = table_meta::load(&mut c, None, &db, &table).await?;
        if meta.is_view {
            return fail(format!("{db}.{table} is a view; import into a table."));
        }
        let generated: Vec<String> = meta.columns.iter().filter(|c| c.is_generated).map(|c| fold_case(&c.name)).collect();
        if let Some((m, _)) = req.mapping.iter().zip(&mapped).find(|(_, key)| generated.contains(key)) {
            return fail(format!("Column \"{}\" is generated and can't be imported into.", m.column));
        }
        meta.columns.into_iter().map(|c| (c.name, c.type_name)).collect()
    };
    let mut names = vec![];
    let mut categories = vec![];
    for (m, key) in req.mapping.iter().zip(&mapped) {
        let Some((name, type_name)) = columns.iter().find(|(name, _)| fold_case(name) == *key) else {
            return fail(format!("Table {table} has no column \"{}\".", m.column));
        };
        names.push(q(name));
        categories.push(Category::of(type_name));
    }

    let target = qq(&db, &table);
    let mut tail = String::new();
    if req.mode == "update" {
        // MySQL 8.0.19+ deprecates VALUES() here in favour of a row alias, which MariaDB doesn't support.
        let alias = has_row_alias(c.server_version());
        let updates: Vec<String> = names.iter().map(|n| if alias { format!("{n} = zs_new.{n}") } else { format!("{n} = VALUES({n})") }).collect();
        tail = format!("\n{}ON DUPLICATE KEY UPDATE {}", if alias { "AS zs_new " } else { "" }, updates.join(", "));
    }
    let truncate_sql = match (req.truncate, req.transaction) {
        (false, _) => None,
        (true, true) => Some(format!("DELETE FROM {target}")),
        (true, false) => Some(format!("TRUNCATE TABLE {target}")),
    };
    let insert = InsertSql {
        categories,
        head: format!("{verb} INTO {target} ({}) VALUES\n", names.join(", ")),
        tail,
        no_backslash_escapes: c.no_backslash_escapes(),
        options: req,
    };
    let req = &insert.options;

    if req.dry_run {
        let sample = block_in_place(|| -> Result<Vec<String>> {
            let mut src = SourceReader::open(&file, &req.source)?;
            let mut tuples = vec![];
            while tuples.len() < 3
                && let Some(row) = src.next()?
            {
                tuples.push(insert.tuple(&row));
            }
            Ok(tuples)
        })?;
        let insert_sql = (!sample.is_empty()).then(|| insert.statement(sample.iter().map(String::as_str)));
        return Ok(json!({ "createSql": create_sql, "truncateSql": truncate_sql, "insertSql": insert_sql }));
    }

    let total = block_in_place(|| count_rows(&file, &req.source, ct))?;
    if let Some(sql) = &create_sql {
        c.exec(Some(log), sql, &[]).await?;
    }
    if req.transaction {
        c.exec(Some(log), "START TRANSACTION", &[]).await?;
    }
    if let Some(sql) = &truncate_sql {
        c.exec(Some(log), sql, &[]).await?;
    }
    let source = block_in_place(|| SourceReader::open(&file, &req.source))?;
    c.timeout = None;
    let id = store.add_job(ImportJob {
        id: util::new_id(),
        sid: ses.id.clone(),
        last_used: Mutex::new(Instant::now()),
        work: tokio::sync::Mutex::new(Some(Work {
            conn: c,
            source,
            in_transaction: req.transaction,
            insert,
            total,
            processed: 0,
            affected: 0,
            warnings: 0,
            error_count: 0,
            warning_samples: vec![],
            done: false,
        })),
    });
    log.add(format!("/* Importing {} rows from {} into {db}.{table} */", thousands(total), file.name));
    Ok(json!({ "jobId": id, "total": total }))
}

/// Whether INSERT … VALUES … AS alias works (MySQL 8.0.19 and later).
fn has_row_alias(version: &str) -> bool {
    let number = |m: &regex::Captures, i| m.get(i).and_then(|g| g.as_str().parse::<u32>().ok());
    !contains_ignore_case(version, "mariadb")
        && regex!(r"^([0-9]+)\.([0-9]+)\.([0-9]+)")
            .captures(version)
            .is_some_and(|m| (number(&m, 1), number(&m, 2), number(&m, 3)) >= (Some(8), Some(0), Some(19)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_aliases_need_mysql_8_0_19() {
        for (version, expected) in [
            ("8.0.19", true),
            ("8.4.3-debug", true),
            ("9.1.0", true),
            ("8.0.18", false),
            ("5.7.44-log", false),
            ("11.4.4-MariaDB", false),
            ("x", false),
        ] {
            assert_eq!(has_row_alias(version), expected, "{version}");
        }
    }
}
