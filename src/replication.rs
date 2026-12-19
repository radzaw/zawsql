//! Replication status of a server, as a replica (one entry per channel / named connection) and as a primary (binary
//! log, GTIDs, replicas). MySQL 8.x and MariaDB use different statements and column names (Source_* / Replica_* vs.
//! Master_* / Slave_*); this normalizes them. Polled by the UI, so not logged. Also starts and stops replication and
//! skips a failed transaction.

use crate::db::{Conn, RowMap};
use crate::error::{Error, Result};
use crate::server_info::{first_i64, first_of, is_on, kind, pairs};
use crate::sqllog::SqlLog;
use crate::values::quote;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::LazyLock;
use tokio_util::sync::CancellationToken;

const PARSE_ERROR: i32 = 1064;

/// The rows of the first statement the server understands, and the message when it denied access.
async fn first_answer(c: &mut Conn, statements: &[&str]) -> Result<(Vec<RowMap>, Option<String>)> {
    for sql in statements {
        match c.rows(None, sql, &[]).await {
            // Unknown syntax / table / variable on this server version: try the next form.
            Err(Error::Db { code: PARSE_ERROR | 1146 | 1193, .. }) => {}
            Err(Error::Db { code: 1227 | 1142 | 1044, message }) => return Ok((vec![], Some(message))),
            r => return Ok((r?, None)),
        }
    }
    Ok((vec![], None))
}

async fn replica_status(c: &mut Conn) -> Result<(Vec<RowMap>, Option<String>)> {
    if c.is_mariadb() {
        first_answer(c, &["SHOW ALL REPLICAS STATUS", "SHOW ALL SLAVES STATUS", "SHOW SLAVE STATUS"]).await
    } else {
        first_answer(c, &["SHOW REPLICA STATUS", "SHOW SLAVE STATUS"]).await
    }
}

fn channel_name(r: &RowMap) -> &str {
    first_of(r, &["Channel_Name", "Connection_name"]).unwrap_or_default()
}

/// Whether the applier (SQL thread) stopped with an error.
fn applier_failed(r: &RowMap) -> bool {
    first_i64(r, &["Last_SQL_Errno"]).is_some_and(|n| n > 0)
}

/// An applier worker's error (MySQL's multi-threaded replica reports only "Coordinator stopped …" in the status).
struct WorkerError {
    number: i64,
    message: Option<String>,
    time: Option<String>,
    transaction: Option<String>,
}

const FILTERS: &[&str] = &[
    "Replicate_Do_DB",
    "Replicate_Ignore_DB",
    "Replicate_Do_Table",
    "Replicate_Ignore_Table",
    "Replicate_Wild_Do_Table",
    "Replicate_Wild_Ignore_Table",
    "Replicate_Rewrite_DB",
    "Replicate_Do_Domain_Ids",
    "Replicate_Ignore_Domain_Ids",
];

/// One replica channel with MySQL's and MariaDB's column names mapped to the same fields.
fn channel(r: &RowMap, worker_error: Option<&WorkerError>) -> Value {
    let s = |names: &[&str]| first_of(r, names);
    let n = |names: &[&str]| first_i64(r, names);
    let filters: Vec<Value> = FILTERS.iter().filter_map(|f| Some(json!({ "name": f, "value": s(&[f])? }))).collect();
    json!({
        "channel": channel_name(r),
        "sourceHost": s(&["Source_Host", "Master_Host"]),
        "sourcePort": n(&["Source_Port", "Master_Port"]),
        "sourceUser": s(&["Source_User", "Master_User"]),
        "sourceServerId": n(&["Source_Server_Id", "Master_Server_Id"]),
        "sourceUuid": s(&["Source_UUID", "Master_UUID"]),
        "ioRunning": s(&["Replica_IO_Running", "Slave_IO_Running"]).unwrap_or("No"),
        "sqlRunning": s(&["Replica_SQL_Running", "Slave_SQL_Running"]).unwrap_or("No"),
        "ioState": s(&["Replica_IO_State", "Slave_IO_State"]),
        "sqlState": s(&["Replica_SQL_Running_State", "Slave_SQL_Running_State"]),
        "lagSeconds": n(&["Seconds_Behind_Source", "Seconds_Behind_Master"]),
        "readFile": s(&["Source_Log_File", "Master_Log_File"]),
        "readPos": n(&["Read_Source_Log_Pos", "Read_Master_Log_Pos"]),
        "execFile": s(&["Relay_Source_Log_File", "Relay_Master_Log_File"]),
        "execPos": n(&["Exec_Source_Log_Pos", "Exec_Master_Log_Pos"]),
        "relayFile": s(&["Relay_Log_File"]),
        "relayPos": n(&["Relay_Log_Pos"]),
        "relaySpace": n(&["Relay_Log_Space"]),
        "ioError": last_error(r, "IO", None),
        "sqlError": last_error(r, "SQL", worker_error),
        "retrievedGtid": s(&["Retrieved_Gtid_Set"]),
        "executedGtid": s(&["Executed_Gtid_Set"]),
        "autoPosition": s(&["Auto_Position"]) == Some("1"),
        "usingGtid": s(&["Using_Gtid"]),
        "gtidIoPos": s(&["Gtid_IO_Pos"]),
        "gtidSlavePos": s(&["Gtid_Slave_Pos"]),
        "sqlDelay": n(&["SQL_Delay"]).unwrap_or(0),
        "sqlRemainingDelay": n(&["SQL_Remaining_Delay"]),
        "ssl": s(&["Source_SSL_Allowed", "Master_SSL_Allowed"]) == Some("Yes"),
        "parallelMode": s(&["Parallel_Mode"]),
        "retriedTransactions": n(&["Retried_transactions"]),
        "filters": filters,
    })
}

/// The error the "IO" or "SQL" thread stopped with, if any.
fn last_error(r: &RowMap, thread: &str, worker: Option<&WorkerError>) -> Option<Value> {
    let field = |suffix: &str| first_of(r, &[&format!("Last_{thread}_{suffix}")]);
    let number = field("Errno")?.parse::<i64>().ok().filter(|n| *n > 0)?;
    let (message, time) = (field("Error"), field("Error_Timestamp"));
    Some(match worker {
        // The worker's error says what actually failed; the coordinator's message only points to it.
        Some(w) => json!({
            "number": w.number, "message": w.message, "time": w.time.as_deref().or(time), "transaction": w.transaction, "coordinator": message,
        }),
        None => json!({ "number": number, "message": message, "time": time, "transaction": null, "coordinator": null }),
    })
}

/// The latest error of each channel's applier workers (MySQL).
async fn worker_errors(c: &mut Conn) -> Result<HashMap<String, WorkerError>> {
    let sql = "\
SELECT CHANNEL_NAME, WORKER_ID, LAST_ERROR_NUMBER, LAST_ERROR_MESSAGE, LAST_ERROR_TIMESTAMP, LAST_APPLIED_TRANSACTION, APPLYING_TRANSACTION
FROM performance_schema.replication_applier_status_by_worker WHERE LAST_ERROR_NUMBER <> 0 ORDER BY LAST_ERROR_TIMESTAMP DESC";
    let rows = match c.rows(None, sql, &[]).await {
        Err(e) if e.is_db() => vec![], // performance_schema off: keep the coordinator's message
        r => r?,
    };
    let mut errors = HashMap::new();
    for r in rows {
        errors.entry(r.str("CHANNEL_NAME")).or_insert_with(|| WorkerError {
            number: r.num("LAST_ERROR_NUMBER").unwrap_or(0),
            message: r.opt("LAST_ERROR_MESSAGE"),
            time: r.opt("LAST_ERROR_TIMESTAMP"),
            transaction: r.opt("APPLYING_TRANSACTION").filter(|t| !t.is_empty()),
        });
    }
    Ok(errors)
}

pub async fn status(c: &mut Conn) -> Result<Value> {
    let mariadb = c.is_mariadb();
    let mut notes = vec![];

    let sql = "\
SHOW GLOBAL VARIABLES WHERE Variable_name IN ('server_id', 'server_uuid', 'log_bin', 'binlog_format', 'read_only', 'super_read_only',
  'gtid_mode', 'gtid_executed', 'gtid_binlog_pos', 'gtid_current_pos', 'gtid_slave_pos', 'gtid_domain_id', 'log_replica_updates',
  'log_slave_updates', 'replica_parallel_workers', 'slave_parallel_threads', 'sync_binlog', 'binlog_expire_logs_seconds', 'expire_logs_days')";
    let vars = pairs(c.rows(None, sql, &[]).await?);
    let v = |name: &str| vars.get(name).filter(|v| !v.is_empty());
    let n = |name: &str| v(name)?.parse::<i64>().ok();

    let (replicas, denied) = replica_status(c).await?;
    if let Some(m) = denied {
        notes.push(format!("Replica status needs the REPLICATION CLIENT (or REPLICATION SLAVE ADMIN) privilege: {m}"));
    }
    let workers = if !mariadb && replicas.iter().any(applier_failed) { worker_errors(c).await? } else { HashMap::new() };
    let channels: Vec<Value> = replicas.iter().map(|r| channel(r, workers.get(channel_name(r)))).collect();

    let log_bin = is_on(v("log_bin"));
    let mut binlog = Value::Null;
    if log_bin {
        let (rows, denied) = first_answer(c, &["SHOW BINARY LOG STATUS", "SHOW BINLOG STATUS", "SHOW MASTER STATUS"]).await?;
        if let Some(m) = denied {
            notes.push(format!("Binary log status needs the REPLICATION CLIENT privilege: {m}"));
        }
        if let Some(b) = rows.first() {
            binlog = json!({
                "file": first_of(b, &["File"]),
                "position": first_i64(b, &["Position"]),
                "doDb": first_of(b, &["Binlog_Do_DB"]),
                "ignoreDb": first_of(b, &["Binlog_Ignore_DB"]),
            });
        }
    }

    let (hosts, _) = first_answer(c, &[if mariadb { "SHOW REPLICA HOSTS" } else { "SHOW REPLICAS" }, "SHOW SLAVE HOSTS"]).await?;
    let host = |r: &RowMap| {
        json!({
            "serverId": first_i64(r, &["Server_Id"]),
            "host": first_of(r, &["Host"]),
            "port": first_i64(r, &["Port"]),
            "uuid": first_of(r, &["Replica_UUID", "Slave_UUID"]),
        })
    };
    let registered: Vec<Value> = hosts.iter().map(host).collect();

    let sql = "\
SELECT ID, USER, HOST, TIME, STATE FROM information_schema.PROCESSLIST
WHERE COMMAND IN ('Binlog Dump', 'Binlog Dump GTID') ORDER BY ID";
    let threads = match c.rows(None, sql, &[]).await {
        Err(e) if e.is_db() => {
            notes.push(format!("Connected replicas can't be listed: {e}"));
            vec![]
        }
        r => r?,
    };
    let thread = |r: &RowMap| {
        json!({
            "thread": r.num::<i64>("ID"), "user": r.get("USER"), "host": r.get("HOST"), "seconds": r.num::<i64>("TIME"), "state": r.get("STATE"),
        })
    };
    let connected: Vec<Value> = threads.iter().map(thread).collect();

    let sql = "\
SHOW GLOBAL STATUS WHERE Variable_name IN ('Rpl_semi_sync_source_status', 'Rpl_semi_sync_master_status', 'Rpl_semi_sync_replica_status',
  'Rpl_semi_sync_slave_status', 'Rpl_semi_sync_source_clients', 'Rpl_semi_sync_master_clients')";
    let semi_sync: Map<String, Value> = pairs(c.rows(None, sql, &[]).await?)
        .0
        .into_iter()
        .map(|(name, value)| (name.replace("_master_", "_source_").replace("_slave_", "_replica_"), json!(value)))
        .collect();

    let is_replica = !channels.is_empty();
    let is_primary = log_bin && !(connected.is_empty() && registered.is_empty());
    let role = match (is_replica, is_primary) {
        (true, true) => "both",
        (true, false) => "replica",
        (false, true) => "primary",
        (false, false) => "standalone",
    };
    Ok(json!({
        "server": kind(c),
        "version": c.server_version(),
        "role": role,
        "identity": {
            "serverId": n("server_id"),
            "serverUuid": v("server_uuid"),
            "readOnly": is_on(v("read_only")),
            "superReadOnly": is_on(v("super_read_only")),
            "logBin": log_bin,
            "binlogFormat": v("binlog_format"),
            "logReplicaUpdates": is_on(v("log_replica_updates").or_else(|| v("log_slave_updates"))),
            "parallelWorkers": n("replica_parallel_workers").or_else(|| n("slave_parallel_threads")),
            "syncBinlog": n("sync_binlog"),
            "binlogExpireSeconds": n("binlog_expire_logs_seconds").or_else(|| Some(n("expire_logs_days")? * 86400)),
        },
        "gtid": {
            "mode": v("gtid_mode"),
            "executed": v("gtid_executed"),
            "binlogPos": v("gtid_binlog_pos"),
            "currentPos": v("gtid_current_pos"),
            "slavePos": v("gtid_slave_pos"),
            "domainId": n("gtid_domain_id"),
        },
        "channels": channels,
        "binlog": binlog,
        "registered": registered,
        "connected": connected,
        "semiSync": if semi_sync.is_empty() { Value::Null } else { Value::Object(semi_sync) },
        "notes": notes,
    }))
}

#[derive(Deserialize)]
pub struct ActionRequest {
    channel: Option<String>,
    /// For "skip": the failed transaction (GTID) the user saw, so a different one is never skipped.
    transaction: Option<String>,
}

/// Runs "start", "stop" or "skip" on a channel; empty = the default one. Returns what was skipped, else null.
pub async fn act(c: &mut Conn, log: &SqlLog, action: &str, r: &ActionRequest) -> Result<Value> {
    let channel = r.channel.as_deref().unwrap_or_default();
    match action {
        "start" => control(c, log, "START", channel, "").await?,
        "stop" => control(c, log, "STOP", channel, "").await?,
        "skip" => return skip(c, log, channel, r.transaction.as_deref()).await,
        _ => return Err(Error::api(format!("Unknown replication action: {action}"))),
    }
    Ok(Value::Null)
}

/// START / STOP REPLICA for one channel (MySQL) or named connection (MariaDB). `thread` limits it to one of the
/// replication threads (" SQL_THREAD").
async fn control(c: &mut Conn, log: &SqlLog, verb: &str, channel: &str, thread: &str) -> Result<()> {
    let name = quote(channel, false);
    let mariadb = c.is_mariadb();
    let sql = |noun: &str| match channel {
        "" => format!("{verb} {noun}{thread}"),
        _ if mariadb => format!("{verb} {noun} {name}{thread}"),
        _ => format!("{verb} {noun}{thread} FOR CHANNEL {name}"),
    };
    match c.exec(Some(log), &sql("REPLICA"), &[]).await {
        // Servers before MySQL 8.0.22 / MariaDB 10.5.1.
        Err(e) if e.db_code() == Some(PARSE_ERROR) => c.exec(Some(log), &sql("SLAVE"), &[]).await?,
        r => r?,
    };
    Ok(())
}

/// Skips the transaction the applier (SQL thread) stopped on and starts the applier again. With MySQL's GTIDs on, the
/// failed GTID is committed as an empty transaction (sql_replica_skip_counter isn't allowed there); otherwise, and on
/// MariaDB, the skip counter skips one event group. Returns the skipped GTID, if known.
async fn skip(c: &mut Conn, log: &SqlLog, channel: &str, expected: Option<&str>) -> Result<Value> {
    let (rows, denied) = replica_status(c).await?;
    if let Some(m) = denied {
        return Err(Error::Api(m));
    }
    let row = rows.iter().find(|r| channel_name(r) == channel).ok_or_else(|| {
        let name = if channel.is_empty() { "(default)".to_string() } else { format!("'{channel}'") };
        Error::api(format!("There is no replication channel {name} on this server."))
    })?;
    if first_of(row, &["Replica_SQL_Running", "Slave_SQL_Running"]) == Some("Yes") {
        return Err(Error::api("The applier (SQL thread) is running, so there is no failed transaction to skip."));
    }
    if !applier_failed(row) {
        return Err(Error::api("The applier (SQL thread) has no error, so there is no failed transaction to skip. Start replication instead."));
    }

    let gtid_mode = if c.is_mariadb() { None } else { c.scalar(None, "SELECT @@GLOBAL.gtid_mode", &[]).await? };
    let skipped = if matches!(gtid_mode.as_deref(), Some("ON" | "ON_PERMISSIVE")) {
        let gtid = find_failed_gtid(c, channel, row).await?;
        if let Some(e) = expected.filter(|e| !e.is_empty() && !e.eq_ignore_ascii_case(&gtid)) {
            return Err(Error::api(format!("The applier now stops on transaction {gtid}, not {e}. Refresh and check the error again.")));
        }
        Some(gtid)
    } else {
        None
    };

    // From here on it runs to the end, even when the page goes away: the connection returns to the pool.
    c.bind(CancellationToken::new());
    if let Some(gtid) = &skipped {
        // An empty transaction with the failed GTID: the applier then treats that transaction as already applied.
        c.exec(Some(log), &format!("SET GTID_NEXT = {}", quote(gtid, false)), &[]).await?;
        let mut result = c.exec(Some(log), "BEGIN", &[]).await;
        if result.is_ok() {
            result = c.exec(Some(log), "COMMIT", &[]).await;
        }
        c.exec(Some(log), "SET GTID_NEXT = 'AUTOMATIC'", &[]).await?;
        result?;
    } else if c.is_mariadb() {
        // The skip counter belongs to the session's default connection (the named connections of multi-source replication).
        c.exec(Some(log), &format!("SET @@SESSION.default_master_connection = {}", quote(channel, false)), &[]).await?;
        let result = c.exec(Some(log), "SET GLOBAL sql_slave_skip_counter = 1", &[]).await;
        c.exec(Some(log), "SET @@SESSION.default_master_connection = ''", &[]).await?;
        result?;
    } else {
        match c.exec(Some(log), "SET GLOBAL sql_replica_skip_counter = 1", &[]).await {
            // Before MySQL 8.0.26.
            Err(e) if e.db_code() == Some(1193) => c.exec(Some(log), "SET GLOBAL sql_slave_skip_counter = 1", &[]).await?,
            r => r?,
        };
    }
    control(c, log, "START", channel, " SQL_THREAD").await?;
    Ok(json!({ "transaction": skipped }))
}

async fn find_failed_gtid(c: &mut Conn, channel: &str, status: &RowMap) -> Result<String> {
    let sql = "\
SELECT APPLYING_TRANSACTION, LAST_ERROR_MESSAGE FROM performance_schema.replication_applier_status_by_worker
WHERE CHANNEL_NAME = @p0 AND LAST_ERROR_NUMBER <> 0 ORDER BY LAST_ERROR_TIMESTAMP DESC";
    let rows = match c.rows(None, sql, &[channel.into()]).await {
        Err(e) if e.is_db() => vec![], // performance_schema off: the status message may still name the transaction
        r => r?,
    };
    let workers: Vec<_> = rows.iter().map(|w| (w.get("APPLYING_TRANSACTION"), w.get("LAST_ERROR_MESSAGE"))).collect();
    failed_gtid(&workers, first_of(status, &["Last_SQL_Error"]))
        .ok_or_else(|| Error::api("The GTID of the failed transaction can't be determined, so it can't be skipped here."))
}

/// The GTID of the transaction the applier failed on (MySQL): from the workers (applying transaction, error message),
/// else from the status message. Only a well-formed GTID (uuid:n, or uuid:tag:n since MySQL 8.3) is accepted: it is
/// embedded in SET GTID_NEXT.
fn failed_gtid(workers: &[(Option<&str>, Option<&str>)], status_message: Option<&str>) -> Option<String> {
    static IN_MESSAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"transaction '([^']+)'").unwrap());
    static GTID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}(:[A-Za-z_][A-Za-z0-9_]{0,31})?:[0-9]+$").unwrap());
    let from_message = |m: &str| Some(IN_MESSAGE.captures(m)?[1].to_string());
    workers
        .iter()
        .flat_map(|(applying, message)| [applying.map(str::to_string), message.and_then(from_message)])
        .chain([status_message.and_then(from_message)])
        .flatten()
        .find(|g| GTID.is_match(g))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cols: &[(&str, Option<&str>)]) -> RowMap {
        RowMap(cols.iter().map(|(k, v)| (k.to_string(), v.map(str::to_string))).collect())
    }

    #[test]
    fn the_failed_gtid_comes_from_the_worker_or_the_error_message() {
        let failed = |applying: &str, message: Option<&str>, status: Option<&str>| failed_gtid(&[(Some(applying), message)], status);
        let g = "3e11fa47-71ca-11e1-9e33-c80aa9429562:23";
        let worker = format!("Worker 1 failed executing transaction '{g}' at source log binlog.000002, end_log_pos 1234");
        let coordinator = format!("Coordinator stopped ... Worker 1 failed executing transaction '{g}' at ...");
        assert_eq!(failed(g, None, None).as_deref(), Some(g));
        assert_eq!(failed("", Some(&worker), None).as_deref(), Some(g));
        assert_eq!(failed_gtid(&[], Some(&coordinator)).as_deref(), Some(g));
        let tagged = "3e11fa47-71ca-11e1-9e33-c80aa9429562:tag_1:5";
        assert_eq!(failed(tagged, None, None).as_deref(), Some(tagged));
        assert_eq!(failed("ANONYMOUS", Some("failed executing transaction 'ANONYMOUS' at"), Some("x")), None);
        assert_eq!(failed("x'; DROP TABLE t; --", None, None), None);
    }

    #[test]
    fn mysql_replica_status_columns_are_normalized() {
        let my = channel(
            &row(&[
                ("Channel_Name", Some("")),
                ("Source_Host", Some("db1")),
                ("Source_Port", Some("3306")),
                ("Replica_IO_Running", Some("Yes")),
                ("Replica_SQL_Running", Some("No")),
                ("Seconds_Behind_Source", None),
                ("Last_SQL_Errno", Some("1062")),
                ("Last_SQL_Error", Some("Duplicate entry")),
                ("Last_SQL_Error_Timestamp", Some("251003 10:00:00")),
                ("Last_IO_Errno", Some("0")),
                ("Retrieved_Gtid_Set", Some("uuid:1-5")),
                ("Auto_Position", Some("1")),
                ("SQL_Delay", Some("3600")),
                ("Replicate_Do_DB", Some("shop")),
            ]),
            None,
        );
        assert_eq!((&my["sourceHost"], &my["sqlRunning"], &my["lagSeconds"]), (&json!("db1"), &json!("No"), &json!(null)));
        let error = json!({ "number": 1062, "message": "Duplicate entry", "time": "251003 10:00:00", "transaction": null, "coordinator": null });
        assert_eq!((&my["sqlError"], &my["ioError"]), (&error, &json!(null)));
        assert_eq!((&my["autoPosition"], &my["sqlDelay"]), (&json!(true), &json!(3600)));
        assert_eq!(my["filters"], json!([{ "name": "Replicate_Do_DB", "value": "shop" }]));
    }

    #[test]
    fn the_workers_error_replaces_the_coordinators() {
        let coordinator = "Coordinator stopped because there were error(s) in the worker(s).";
        let worker = WorkerError {
            number: 1062,
            message: Some("Duplicate entry '100' for key 'PRIMARY'".into()),
            time: Some("2026-10-03 19:07:02".into()),
            transaction: Some("uuid:32".into()),
        };
        let ch = channel(&row(&[("Last_SQL_Errno", Some("1062")), ("Last_SQL_Error", Some(coordinator))]), Some(&worker));
        let expected = json!({
            "number": 1062, "message": "Duplicate entry '100' for key 'PRIMARY'", "time": "2026-10-03 19:07:02",
            "transaction": "uuid:32", "coordinator": coordinator,
        });
        assert_eq!(ch["sqlError"], expected);
    }

    #[test]
    fn mariadb_replica_status_columns_are_normalized() {
        let maria = channel(
            &row(&[
                ("Connection_name", Some("eu")),
                ("Master_Host", Some("db2")),
                ("Slave_IO_Running", Some("Connecting")),
                ("Slave_SQL_Running", Some("Yes")),
                ("Seconds_Behind_Master", Some("42")),
                ("Using_Gtid", Some("Slave_Pos")),
                ("Gtid_Slave_Pos", Some("0-1-17")),
                ("Parallel_Mode", Some("optimistic")),
            ]),
            None,
        );
        assert_eq!((&maria["channel"], &maria["sourceHost"], &maria["ioRunning"]), (&json!("eu"), &json!("db2"), &json!("Connecting")));
        assert_eq!((&maria["lagSeconds"], &maria["gtidSlavePos"], &maria["filters"]), (&json!(42), &json!("0-1-17"), &json!([])));
    }
}
