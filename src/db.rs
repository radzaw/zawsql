//! The connection wrapper every module talks to the server through. Statements run over the text protocol, with
//! parameters put in as literals, so what the SQL log shows is what the server gets.

use crate::error::{Error, Result};
use crate::sqllog::SqlLog;
use crate::util;
use crate::values::{Arg, ColumnInfo, ResultSet};
use indexmap::IndexMap;
use mysql_async::consts::StatusFlags;
use mysql_async::prelude::Queryable;
use mysql_async::{Opts, Value};
use regex::Regex;
use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Quotes an identifier: `name`.
pub fn q(ident: &str) -> String {
    format!("`{}`", ident.replace('`', "``"))
}

/// Quotes a qualified name: `db`.`name`.
pub fn qq(db: &str, name: &str) -> String {
    format!("{}.{}", q(db), q(name))
}

/// A row by column name (case ignored). Serializes as a JSON object.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(transparent)]
pub struct RowMap(pub IndexMap<String, Option<String>>);

impl RowMap {
    /// The value; `None` when it is NULL or there is no such column.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.find(name).and_then(|v| v.as_deref())
    }

    /// The value as an owned string; `None` when it is NULL or there is no such column.
    pub fn opt(&self, name: &str) -> Option<String> {
        self.get(name).map(str::to_string)
    }

    /// The value, or "" when it is NULL or missing.
    pub fn str(&self, name: &str) -> String {
        self.get(name).unwrap_or_default().to_string()
    }

    /// The value as a number; `None` when it is NULL, missing or not a number.
    pub fn num<T: std::str::FromStr>(&self, name: &str) -> Option<T> {
        self.get(name)?.trim().parse().ok()
    }

    /// Whether the column exists.
    pub fn has(&self, name: &str) -> bool {
        self.find(name).is_some()
    }

    pub fn set(&mut self, name: &str, value: Option<String>) {
        let key = self.0.keys().find(|k| k.eq_ignore_ascii_case(name)).cloned().unwrap_or_else(|| name.to_string());
        self.0.insert(key, value);
    }

    fn find(&self, name: &str) -> Option<&Option<String>> {
        self.0.get(name).or_else(|| self.0.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v))
    }
}

/// What a statement reports besides its rows.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ExecResult {
    /// Rows matched or changed, over all of the statement's results.
    pub affected: u64,
    /// The last generated AUTO_INCREMENT value; 0 when there is none.
    pub insert_id: u64,
}

/// Receives a query's rows one at a time, unformatted (see [`Conn::stream`]). `None` is NULL.
pub trait RowSink: Send {
    fn columns(&mut self, _columns: &[ColumnInfo]) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }
    fn row(&mut self, row: Vec<Option<Vec<u8>>>) -> impl Future<Output = Result<()>> + Send;
}

/// A server connection, bound to the request using it: when the request is cancelled or the time limit is reached,
/// the running statement is killed on the server and the call returns an error.
pub struct Conn {
    inner: mysql_async::Conn,
    /// How to reach the server for KILL QUERY.
    opts: Opts,
    ct: CancellationToken,
    /// Time limit per statement; `None` waits forever.
    pub timeout: Option<Duration>,
    version: String,
    /// The default database as last set through [`Conn::use_db`] (or noted with [`Conn::note_database`]).
    database: Option<String>,
    no_backslash_escapes: bool,
    broken: bool,
}

impl Conn {
    pub async fn new(inner: mysql_async::Conn, opts: Opts, timeout: Option<Duration>, ct: CancellationToken) -> Result<Conn> {
        let mut c = Conn { inner, opts, ct, timeout, version: String::new(), database: None, no_backslash_escapes: false, broken: false };
        c.version = c.scalar(None, "SELECT VERSION()", &[]).await?.unwrap_or_default();
        Ok(c)
    }

    /// Binds the connection to the request that is about to use it.
    pub fn bind(&mut self, ct: CancellationToken) {
        self.ct = ct;
    }

    /// Whether the request this connection is bound to was cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.ct.is_cancelled()
    }

    pub fn thread_id(&self) -> u32 {
        self.inner.id()
    }

    /// "8.4.3", "11.4.4-MariaDB-…".
    pub fn server_version(&self) -> &str {
        &self.version
    }

    pub fn is_mariadb(&self) -> bool {
        util::contains_ignore_case(&self.version, "mariadb")
    }

    pub fn database(&self) -> Option<&str> {
        self.database.as_deref()
    }

    /// Records the default database after statements that may have changed it (USE in a query tab).
    pub fn note_database(&mut self, db: Option<String>) {
        self.database = db;
    }

    /// Whether this session reads a backslash in a string literal as an ordinary character.
    pub fn no_backslash_escapes(&self) -> bool {
        self.no_backslash_escapes
    }

    /// Whether the connection is usable (as far as is known without asking the server).
    pub fn is_open(&self) -> bool {
        !self.broken && !self.inner.is_disconnected()
    }

    /// Asks the server whether the connection still works.
    pub async fn ping(&mut self) -> bool {
        self.is_open() && matches!(tokio::time::timeout(Duration::from_secs(10), self.inner.ping()).await, Ok(Ok(())))
    }

    pub async fn close(self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.inner.disconnect()).await;
    }

    pub async fn use_db(&mut self, db: &str) -> Result<()> {
        self.exec(None, &format!("USE {}", q(db)), &[]).await?;
        self.database = Some(db.to_string());
        Ok(())
    }

    /// Runs a statement and returns its first result set. `@p0`, `@p1` … in it stand for `args`; it is logged with
    /// the values in place (pass `None` as `log` for statements the user shouldn't see).
    pub async fn query(&mut self, log: Option<&SqlLog>, sql: &str, args: &[Arg]) -> Result<ResultSet> {
        self.query_limit(log, sql, args, usize::MAX).await
    }

    /// Like [`Conn::query`], keeping at most `max_rows` rows.
    pub async fn query_limit(&mut self, log: Option<&SqlLog>, sql: &str, args: &[Arg], max_rows: usize) -> Result<ResultSet> {
        let mut first = None;
        self.logged(log, sql, args, max_rows, &mut |rs| {
            first.get_or_insert(rs);
        })
        .await?;
        Ok(first.unwrap_or_default())
    }

    pub async fn rows(&mut self, log: Option<&SqlLog>, sql: &str, args: &[Arg]) -> Result<Vec<RowMap>> {
        let rs = self.query(log, sql, args).await?;
        let names: Vec<String> = rs.columns.into_iter().map(|c| c.name).collect();
        Ok(rs.rows.into_iter().map(|row| RowMap(names.iter().cloned().zip(row).collect())).collect())
    }

    /// The first column of every row (NULL as "").
    pub async fn column(&mut self, log: Option<&SqlLog>, sql: &str, args: &[Arg]) -> Result<Vec<String>> {
        let rs = self.query(log, sql, args).await?;
        Ok(rs.rows.into_iter().map(|r| r.into_iter().next().flatten().unwrap_or_default()).collect())
    }

    /// The first value of the first row.
    pub async fn scalar(&mut self, log: Option<&SqlLog>, sql: &str, args: &[Arg]) -> Result<Option<String>> {
        let rs = self.query(log, sql, args).await?;
        Ok(rs.rows.into_iter().next().and_then(|r| r.into_iter().next()).flatten())
    }

    /// Runs a statement for its effect.
    pub async fn exec(&mut self, log: Option<&SqlLog>, sql: &str, args: &[Arg]) -> Result<ExecResult> {
        self.logged(log, sql, args, 0, &mut |_| {}).await
    }

    async fn logged(
        &mut self,
        log: Option<&SqlLog>,
        sql: &str,
        args: &[Arg],
        max_rows: usize,
        on_set: &mut (dyn FnMut(ResultSet) + Send),
    ) -> Result<ExecResult> {
        let line = log.map(|l| (l, l.add(substitute(sql, args, false))));
        let text = substitute(sql, args, self.no_backslash_escapes);
        let result = self.run(&text, max_rows, None, on_set).await;
        if let Some((l, n)) = line {
            l.finish(n);
        }
        result
    }

    /// Runs SQL text as it is (possibly several statements, or one with several results) and hands over each result
    /// set as soon as it is read, with at most `max_rows` rows. `stop` ends just this statement, with error 1317.
    pub async fn run(
        &mut self,
        sql: &str,
        max_rows: usize,
        stop: Option<&CancellationToken>,
        on_set: &mut (dyn FnMut(ResultSet) + Send),
    ) -> Result<ExecResult> {
        let guard = self.guard(stop);
        let inner = &mut self.inner;
        let work = async move {
            let mut res = inner.query_iter(sql).await?;
            let mut out = ExecResult::default();
            // `None` after the last result; a statement without rows has a result without columns.
            while let Some(cols) = res.columns() {
                if !cols.is_empty() {
                    let columns: Vec<ColumnInfo> = cols.iter().map(ColumnInfo::from_column).collect();
                    let mut rs = ResultSet { columns, ..Default::default() };
                    while let Some(row) = res.next().await? {
                        if rs.rows.len() >= max_rows {
                            rs.truncated = true; // the rest is read and dropped
                            continue;
                        }
                        let values = row.unwrap().into_iter().zip(&rs.columns).map(|(v, c)| raw(v).map(|b| c.format(b))).collect();
                        rs.rows.push(values);
                    }
                    on_set(rs);
                } else {
                    out.affected += res.affected_rows();
                    // Beyond i64 it is most likely a negative id, and the page can't hold such a number anyway.
                    out.insert_id = res.last_insert_id().filter(|id| (1..=i64::MAX as u64).contains(id)).unwrap_or(out.insert_id);
                    res.next().await?; // on to the next result
                }
            }
            Ok(out)
        };
        let end = guard.wait(work).await;
        self.settle(end).await
    }

    /// Streams the rows of a query to `sink` without keeping them, for large tables.
    pub async fn stream<S: RowSink>(&mut self, log: Option<&SqlLog>, sql: &str, sink: &mut S) -> Result<()> {
        let line = log.map(|l| (l, l.add(sql)));
        let guard = self.guard(None);
        let inner = &mut self.inner;
        let work = async move {
            let mut res = inner.query_iter(sql).await?;
            let columns: Vec<ColumnInfo> = res.columns_ref().iter().map(ColumnInfo::from_column).collect();
            sink.columns(&columns).await?;
            while let Some(row) = res.next().await? {
                sink.row(row.unwrap().into_iter().map(raw).collect()).await?;
            }
            Ok(())
        };
        let end = guard.wait(work).await;
        let result = self.settle(end).await;
        if let Some((l, n)) = line {
            l.finish(n);
        }
        result
    }

    fn guard(&self, stop: Option<&CancellationToken>) -> Guard {
        Guard { opts: self.opts.clone(), id: self.inner.id(), ct: self.ct.clone(), stop: stop.cloned(), timeout: self.timeout }
    }

    /// Brings the connection back into a known state after a statement.
    async fn settle<T>(&mut self, end: End<T>) -> Result<T> {
        match end {
            End::Done(r) => {
                if let Some(ok) = self.inner.last_ok_packet() {
                    self.no_backslash_escapes = ok.status_flags().contains(StatusFlags::SERVER_STATUS_NO_BACKSLASH_ESCAPES);
                }
                // Errors of the server itself leave the connection usable; I/O and protocol errors, a server shutting
                // down and a killed connection don't.
                if let Err(Error::Db { code: 0 | 1053 | 1927, .. }) = r {
                    self.broken = true;
                }
                r
            }
            End::Killed { error, drained } => {
                if drained {
                    // A KILL that arrived after the statement had finished would hit the next one: let this one take it.
                    let absorb = self.inner.query_drop("DO SLEEP(0)");
                    self.broken = tokio::time::timeout(Duration::from_secs(5), absorb).await.is_err();
                } else {
                    self.broken = true;
                }
                Err(error)
            }
        }
    }
}

enum End<T> {
    Done(Result<T>),
    /// Stopped from outside. `drained`: the server's answer was read to its end.
    Killed {
        error: Error,
        drained: bool,
    },
}

/// What can end a running statement early.
struct Guard {
    opts: Opts,
    id: u32,
    ct: CancellationToken,
    stop: Option<CancellationToken>,
    timeout: Option<Duration>,
}

impl Guard {
    async fn wait<T>(self, work: impl Future<Output = Result<T>> + Send) -> End<T> {
        if self.ct.is_cancelled() {
            return End::Done(Err(Error::Cancelled));
        }
        tokio::pin!(work);
        let stopped = async {
            match &self.stop {
                Some(s) => s.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let timed_out = async {
            match self.timeout {
                Some(t) => tokio::time::sleep(t).await,
                None => std::future::pending().await,
            }
        };
        let error = tokio::select! {
            biased;
            r = &mut work => return End::Done(r),
            _ = self.ct.cancelled() => Error::Cancelled,
            _ = stopped => Error::Db { code: 1317, message: "Query execution was interrupted".into() },
            _ = timed_out => Error::Db { code: -1, message: "The Command Timeout expired before the operation completed.".into() },
        };
        kill_query(&self.opts, self.id).await;
        // The server ends the statement now; the rest of its answer has to be read before the connection is used again.
        let drained = tokio::time::timeout(Duration::from_secs(10), &mut work).await.is_ok();
        End::Killed { error, drained }
    }
}

fn raw(v: Value) -> Option<Vec<u8>> {
    match v {
        Value::NULL => None,
        Value::Bytes(b) => Some(b),
        other => Some(other.as_sql(true).into_bytes()), // not in the text protocol
    }
}

async fn kill_query(opts: &Opts, id: u32) {
    let kill = async {
        if let Ok(mut c) = mysql_async::Conn::new(opts.clone()).await {
            let _ = c.query_drop(format!("KILL QUERY {id}")).await;
            let _ = c.disconnect().await;
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(10), kill).await;
}

/// Puts the arguments in place of `@p0`, `@p1` … (not inside quoted names, which may contain such text).
fn substitute(sql: &str, args: &[Arg], no_backslash_escapes: bool) -> String {
    static PARAM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`[^`]*`|@p(\d+)").unwrap());
    if args.is_empty() {
        return sql.to_string();
    }
    PARAM
        .replace_all(sql, |m: &regex::Captures| match m.get(1).and_then(|i| args.get(i.as_str().parse::<usize>().ok()?)) {
            Some(a) => a.literal(no_backslash_escapes),
            None => m[0].to_string(),
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_identifiers() {
        assert_eq!(q("a`b"), "`a``b`");
        assert_eq!(qq("d", "plain"), "`d`.`plain`");
    }

    #[test]
    fn arguments_are_put_in_once() {
        let args: Vec<Arg> = vec!["@p1".into(), "it's".into(), Arg::Null];
        assert_eq!(substitute("a = @p0 AND b = @p1 OR c = @p2 OR @p10", &args, false), "a = '@p1' AND b = 'it''s' OR c = NULL OR @p10");
        assert_eq!(substitute("`a@p0` = @p0", &args[..1], false), "`a@p0` = '@p1'");
    }

    #[test]
    fn rows_ignore_the_case_of_names() {
        let mut r = RowMap(IndexMap::from([("Name".to_string(), Some("x".to_string())), ("n".to_string(), None)]));
        assert_eq!((r.get("NAME"), r.get("n"), r.has("N"), r.has("z")), (Some("x"), None, true, false));
        r.set("name", Some("7".into()));
        assert_eq!((r.num::<i64>("Name"), r.0.len()), (Some(7), 2));
    }
}
