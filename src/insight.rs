//! Slow query and lock insight: statement digests (performance_schema), the slow query log table, InnoDB lock waits,
//! metadata lock waits, open transactions and the latest deadlock. Polled by the UI, so nothing is written to the
//! SQL log.

use crate::db::{Conn, RowMap};
use crate::error::Result;
use crate::server_info::{is_on, kind, pairs, try_scalar};
use crate::sqllog::SqlLog;
use crate::util;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

const PICO_PER_MS: f64 = 1e9;

async fn performance_schema_on(c: &mut Conn) -> Result<bool> {
    Ok(is_on(c.scalar(None, "SELECT @@performance_schema", &[]).await?.as_deref()))
}

// ---------------------------------------------------------------- top queries

/// Statement digests ordered by total time, with times in milliseconds.
pub async fn top_queries(c: &mut Conn) -> Result<Value> {
    let slow = slow_log_settings(c).await?;
    let unavailable = |reason: String, slow: Value| json!({ "available": false, "reason": reason, "slowLog": slow, "rows": [] });
    if !performance_schema_on(c).await? {
        let reason = "performance_schema is disabled on this server. Set performance_schema=ON in the server configuration and restart it to collect statement statistics.";
        return Ok(unavailable(reason.into(), slow));
    }

    let sample_columns = "SELECT COUNT(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = 'performance_schema' AND TABLE_NAME = 'events_statements_summary_by_digest' AND COLUMN_NAME = 'QUERY_SAMPLE_TEXT'";
    let has_sample = c.scalar(None, sample_columns, &[]).await?.as_deref() != Some("0");
    let sample = if has_sample { ", LEFT(QUERY_SAMPLE_TEXT, 4000) AS QUERY_SAMPLE_TEXT" } else { "" };
    let sql = format!(
        "\
SELECT DIGEST, SCHEMA_NAME, DIGEST_TEXT, COUNT_STAR, SUM_TIMER_WAIT, MAX_TIMER_WAIT, SUM_LOCK_TIME, SUM_ERRORS, SUM_WARNINGS,
       SUM_ROWS_AFFECTED, SUM_ROWS_SENT, SUM_ROWS_EXAMINED, SUM_CREATED_TMP_DISK_TABLES, SUM_CREATED_TMP_TABLES,
       SUM_SELECT_FULL_JOIN, SUM_SELECT_SCAN, SUM_SORT_ROWS, SUM_NO_INDEX_USED, SUM_NO_GOOD_INDEX_USED,
       FIRST_SEEN, LAST_SEEN{sample}
FROM performance_schema.events_statements_summary_by_digest
WHERE DIGEST_TEXT IS NOT NULL
  AND DIGEST_TEXT NOT LIKE '%events_statements_summary_by_digest%'
  AND DIGEST_TEXT NOT LIKE '%INNODB_TRX%'
ORDER BY SUM_TIMER_WAIT DESC
LIMIT 500"
    );
    let rows = match c.rows(None, &sql, &[]).await {
        Err(e) if matches!(e.db_code(), Some(1142 | 1044 | 1227)) => {
            return Ok(unavailable(format!("No access to performance_schema: {e}"), slow));
        }
        r => r?,
    };
    let uptime = "SELECT NOW() - INTERVAL VARIABLE_VALUE SECOND FROM performance_schema.global_status WHERE VARIABLE_NAME = 'Uptime'";
    let server_start = try_scalar(c, uptime).await?;
    let rows: Vec<Value> = rows.iter().map(digest).collect();
    Ok(json!({ "available": true, "reason": null, "hasSample": has_sample, "serverStart": server_start, "slowLog": slow, "rows": rows }))
}

fn digest(r: &RowMap) -> Value {
    let n = |name: &str| r.num::<f64>(name).unwrap_or(0.0);
    json!({
        "digest": r.get("DIGEST"),
        "schema": r.get("SCHEMA_NAME"),
        "text": r.get("DIGEST_TEXT"),
        "sample": r.get("QUERY_SAMPLE_TEXT"),
        "count": n("COUNT_STAR"),
        "totalMs": n("SUM_TIMER_WAIT") / PICO_PER_MS,
        "maxMs": n("MAX_TIMER_WAIT") / PICO_PER_MS,
        "lockMs": n("SUM_LOCK_TIME") / PICO_PER_MS,
        "errors": n("SUM_ERRORS"),
        "warnings": n("SUM_WARNINGS"),
        "rowsAffected": n("SUM_ROWS_AFFECTED"),
        "rowsSent": n("SUM_ROWS_SENT"),
        "rowsExamined": n("SUM_ROWS_EXAMINED"),
        "tmpDisk": n("SUM_CREATED_TMP_DISK_TABLES"),
        "tmpTables": n("SUM_CREATED_TMP_TABLES"),
        "fullJoins": n("SUM_SELECT_FULL_JOIN"),
        "scans": n("SUM_SELECT_SCAN"),
        "sortRows": n("SUM_SORT_ROWS"),
        "noIndex": n("SUM_NO_INDEX_USED"),
        "noGoodIndex": n("SUM_NO_GOOD_INDEX_USED"),
        "firstSeen": r.get("FIRST_SEEN"),
        "lastSeen": r.get("LAST_SEEN"),
    })
}

pub async fn reset_digests(c: &mut Conn, log: &SqlLog) -> Result<()> {
    c.exec(Some(log), "TRUNCATE TABLE performance_schema.events_statements_summary_by_digest", &[]).await?;
    Ok(())
}

// ---------------------------------------------------------------- slow query log

async fn slow_log_settings(c: &mut Conn) -> Result<Value> {
    let sql = "SHOW GLOBAL VARIABLES WHERE Variable_name IN ('slow_query_log', 'long_query_time', 'log_output', 'log_queries_not_using_indexes')";
    let v = pairs(c.rows(None, sql, &[]).await?);
    let output = v.str("log_output");
    Ok(json!({
        "enabled": is_on(v.get("slow_query_log")),
        "longQueryTime": v.num::<f64>("long_query_time").unwrap_or(0.0),
        "output": output,
        "toTable": util::contains_ignore_case(&output, "TABLE"),
        "notUsingIndexes": is_on(v.get("log_queries_not_using_indexes")),
    }))
}

/// The newest entries of mysql.slow_log (only filled when log_output includes TABLE).
pub async fn slow_log(c: &mut Conn, limit: i64) -> Result<Value> {
    let sql = format!(
        "\
SELECT start_time AS `Time`, user_host AS `User`, query_time AS `Query time`, lock_time AS `Lock time`,
       rows_sent AS `Rows sent`, rows_examined AS `Rows examined`, db AS `Database`, CONVERT(sql_text USING utf8mb4) AS `Query`
FROM mysql.slow_log ORDER BY start_time DESC LIMIT {}",
        limit.clamp(1, 5000)
    );
    let log = c.query(None, &sql, &[]).await?;
    Ok(json!({ "settings": slow_log_settings(c).await?, "log": log }))
}

// ---------------------------------------------------------------- locks

const DATA_LOCK_WAITS: &str = "\
SELECT rt.trx_mysql_thread_id AS w_thread, rt.trx_query AS w_query, TIMESTAMPDIFF(SECOND, rt.trx_wait_started, NOW()) AS w_seconds,
       rl.LOCK_MODE AS w_mode, rl.LOCK_TYPE AS lock_type, rl.OBJECT_SCHEMA AS db, rl.OBJECT_NAME AS tbl, rl.INDEX_NAME AS idx, rl.LOCK_DATA AS lock_data,
       bt.trx_mysql_thread_id AS b_thread, bt.trx_query AS b_query, bl.LOCK_MODE AS b_mode,
       TIMESTAMPDIFF(SECOND, bt.trx_started, NOW()) AS b_age, bt.trx_rows_locked AS b_rows_locked, bt.trx_rows_modified AS b_rows_modified,
       pw.USER AS w_user, pw.HOST AS w_host, pb.USER AS b_user, pb.HOST AS b_host, pb.COMMAND AS b_command, pb.TIME AS b_time
FROM performance_schema.data_lock_waits w
JOIN information_schema.INNODB_TRX rt ON rt.trx_id = w.REQUESTING_ENGINE_TRANSACTION_ID
JOIN information_schema.INNODB_TRX bt ON bt.trx_id = w.BLOCKING_ENGINE_TRANSACTION_ID
LEFT JOIN performance_schema.data_locks rl ON rl.ENGINE_LOCK_ID = w.REQUESTING_ENGINE_LOCK_ID
LEFT JOIN performance_schema.data_locks bl ON bl.ENGINE_LOCK_ID = w.BLOCKING_ENGINE_LOCK_ID
LEFT JOIN information_schema.PROCESSLIST pw ON pw.ID = rt.trx_mysql_thread_id
LEFT JOIN information_schema.PROCESSLIST pb ON pb.ID = bt.trx_mysql_thread_id
ORDER BY w_seconds DESC
LIMIT 200";

const INNODB_LOCK_WAITS: &str = "\
SELECT rt.trx_mysql_thread_id AS w_thread, rt.trx_query AS w_query, TIMESTAMPDIFF(SECOND, rt.trx_wait_started, NOW()) AS w_seconds,
       rl.lock_mode AS w_mode, rl.lock_type AS lock_type, rl.lock_table AS lock_table, rl.lock_index AS idx, rl.lock_data AS lock_data,
       bt.trx_mysql_thread_id AS b_thread, bt.trx_query AS b_query, bl.lock_mode AS b_mode,
       TIMESTAMPDIFF(SECOND, bt.trx_started, NOW()) AS b_age, bt.trx_rows_locked AS b_rows_locked, bt.trx_rows_modified AS b_rows_modified,
       pw.USER AS w_user, pw.HOST AS w_host, pb.USER AS b_user, pb.HOST AS b_host, pb.COMMAND AS b_command, pb.TIME AS b_time
FROM information_schema.INNODB_LOCK_WAITS w
JOIN information_schema.INNODB_TRX rt ON rt.trx_id = w.requesting_trx_id
JOIN information_schema.INNODB_TRX bt ON bt.trx_id = w.blocking_trx_id
LEFT JOIN information_schema.INNODB_LOCKS rl ON rl.lock_id = w.requested_lock_id
LEFT JOIN information_schema.INNODB_LOCKS bl ON bl.lock_id = w.blocking_lock_id
LEFT JOIN information_schema.PROCESSLIST pw ON pw.ID = rt.trx_mysql_thread_id
LEFT JOIN information_schema.PROCESSLIST pb ON pb.ID = bt.trx_mysql_thread_id
ORDER BY w_seconds DESC
LIMIT 200";

const METADATA_LOCK_WAITS: &str = "\
SELECT pw.OBJECT_TYPE AS obj_type, pw.OBJECT_SCHEMA AS db, pw.OBJECT_NAME AS name, pw.LOCK_TYPE AS w_mode,
       tw.PROCESSLIST_ID AS w_thread, tw.PROCESSLIST_USER AS w_user, tw.PROCESSLIST_INFO AS w_query, tw.PROCESSLIST_TIME AS w_seconds,
       g.LOCK_TYPE AS b_mode, tb.PROCESSLIST_ID AS b_thread, tb.PROCESSLIST_USER AS b_user, tb.PROCESSLIST_INFO AS b_query,
       tb.PROCESSLIST_COMMAND AS b_command, tb.PROCESSLIST_TIME AS b_time
FROM performance_schema.metadata_locks pw
JOIN performance_schema.threads tw ON tw.THREAD_ID = pw.OWNER_THREAD_ID
JOIN performance_schema.metadata_locks g ON g.OBJECT_TYPE = pw.OBJECT_TYPE AND g.OBJECT_SCHEMA <=> pw.OBJECT_SCHEMA
     AND g.OBJECT_NAME <=> pw.OBJECT_NAME AND g.LOCK_STATUS = 'GRANTED' AND g.OWNER_THREAD_ID <> pw.OWNER_THREAD_ID
JOIN performance_schema.threads tb ON tb.THREAD_ID = g.OWNER_THREAD_ID
WHERE pw.LOCK_STATUS = 'PENDING' AND tb.PROCESSLIST_ID IS NOT NULL
ORDER BY w_seconds DESC
LIMIT 200";

const METADATA_LOCK_WAITERS: &str = "\
SELECT ID, USER, DB, TIME, STATE, LEFT(INFO, 2000) AS INFO FROM information_schema.PROCESSLIST
WHERE STATE LIKE 'Waiting for%metadata lock%' ORDER BY TIME DESC LIMIT 200";

const TRANSACTIONS: &str = "\
SELECT t.trx_id, t.trx_mysql_thread_id AS thread, t.trx_state AS state, TIMESTAMPDIFF(SECOND, t.trx_started, NOW()) AS age,
       t.trx_rows_locked AS rows_locked, t.trx_rows_modified AS rows_modified, t.trx_tables_locked AS tables_locked,
       t.trx_isolation_level AS isolation, LEFT(t.trx_query, 2000) AS query,
       p.USER AS user, p.HOST AS host, p.DB AS db, p.COMMAND AS command, p.TIME AS time, p.STATE AS thread_state
FROM information_schema.INNODB_TRX t
LEFT JOIN information_schema.PROCESSLIST p ON p.ID = t.trx_mysql_thread_id
WHERE t.trx_mysql_thread_id <> CONNECTION_ID()
ORDER BY t.trx_started
LIMIT 200";

pub async fn locks(c: &mut Conn) -> Result<Value> {
    let mariadb = c.is_mariadb();
    // data_lock_waits replaced INNODB_LOCK_WAITS in MySQL 8.0.
    let modern = !mariadb && c.server_version().split('.').next().and_then(|v| v.parse::<u32>().ok()).is_some_and(|major| major >= 8);
    let ps_on = performance_schema_on(c).await?;
    let mut notes = vec![];

    let waits: Vec<Value> = if modern && !ps_on {
        notes.push("performance_schema is disabled, so row lock waits can't be shown.".to_string());
        vec![]
    } else {
        let sql = if modern { DATA_LOCK_WAITS } else { INNODB_LOCK_WAITS };
        let rows = rows_or_note(c, sql, &mut notes, "Row lock waits are not available").await?;
        rows.iter().map(row_wait).collect()
    };

    // Metadata locks (e.g. ALTER TABLE waiting for a transaction that read the table). Without performance_schema's
    // list of them, at least show who is waiting.
    let holders_known = !mariadb && ps_on;
    let sql = if holders_known { METADATA_LOCK_WAITS } else { METADATA_LOCK_WAITERS };
    let rows = rows_or_note(c, sql, &mut notes, "Metadata lock waits are not available").await?;
    let metadata: Vec<Value> = rows.iter().map(if holders_known { metadata_wait } else { metadata_waiter }).collect();

    let rows = rows_or_note(c, TRANSACTIONS, &mut notes, "Transactions are not available").await?;
    let transactions: Vec<Value> = rows.iter().map(transaction).collect();

    let what = "The latest deadlock can't be read (SHOW ENGINE INNODB STATUS needs the PROCESS privilege)";
    let status = rows_or_note(c, "SHOW ENGINE INNODB STATUS", &mut notes, what).await?;
    let deadlock = status.first().and_then(|r| latest_deadlock(r.get("Status")?));

    Ok(json!({
        "waits": waits, "metadata": metadata, "transactions": transactions, "deadlock": deadlock, "notes": notes, "server": kind(c),
    }))
}

/// Runs a query; an error of the server becomes a note instead of failing the whole page.
async fn rows_or_note(c: &mut Conn, sql: &str, notes: &mut Vec<String>, what: &str) -> Result<Vec<RowMap>> {
    match c.rows(None, sql, &[]).await {
        Err(e) if e.is_db() => {
            notes.push(format!("{what}: {e}"));
            Ok(vec![])
        }
        r => r,
    }
}

fn row_wait(r: &RowMap) -> Value {
    let n = |name: &str| r.num::<i64>(name);
    let (db, table) = match r.get("lock_table") {
        Some(t) => split_lock_table(t),
        None => (r.opt("db"), r.opt("tbl")),
    };
    json!({
        "db": db, "table": table, "index": r.get("idx"), "lockType": r.get("lock_type"), "lockData": r.get("lock_data"),
        "waiting": {
            "thread": n("w_thread"), "user": r.get("w_user"), "host": r.get("w_host"), "query": r.get("w_query"),
            "seconds": n("w_seconds"), "mode": r.get("w_mode"),
        },
        "blocking": {
            "thread": n("b_thread"), "user": r.get("b_user"), "host": r.get("b_host"), "query": r.get("b_query"), "mode": r.get("b_mode"),
            "trxAge": n("b_age"), "rowsLocked": n("b_rows_locked"), "rowsModified": n("b_rows_modified"),
            "command": r.get("b_command"), "time": n("b_time"),
        },
    })
}

fn metadata_wait(r: &RowMap) -> Value {
    let n = |name: &str| r.num::<i64>(name);
    json!({
        "objectType": r.get("obj_type"), "db": r.get("db"), "name": r.get("name"),
        "waiting": {
            "thread": n("w_thread"), "user": r.get("w_user"), "query": r.get("w_query"), "seconds": n("w_seconds"), "mode": r.get("w_mode"),
        },
        "blocking": {
            "thread": n("b_thread"), "user": r.get("b_user"), "query": r.get("b_query"), "command": r.get("b_command"),
            "time": n("b_time"), "mode": r.get("b_mode"),
        },
    })
}

fn metadata_waiter(r: &RowMap) -> Value {
    json!({
        "objectType": "TABLE", "db": r.get("DB"), "name": null,
        "waiting": {
            "thread": r.num::<i64>("ID"), "user": r.get("USER"), "query": r.get("INFO"), "seconds": r.num::<i64>("TIME"), "mode": r.get("STATE"),
        },
        "blocking": null,
    })
}

fn transaction(r: &RowMap) -> Value {
    let n = |name: &str| r.num::<i64>(name);
    json!({
        "id": r.get("trx_id"), "thread": n("thread"), "state": r.get("state"), "age": n("age"),
        "rowsLocked": n("rows_locked"), "rowsModified": n("rows_modified"), "tablesLocked": n("tables_locked"),
        "isolation": r.get("isolation"), "query": r.get("query"), "user": r.get("user"), "host": r.get("host"), "db": r.get("db"),
        "command": r.get("command"), "time": n("time"), "threadState": r.get("thread_state"),
    })
}

/// The deadlock section of SHOW ENGINE INNODB STATUS.
fn latest_deadlock(status: &str) -> Option<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"LATEST DETECTED DEADLOCK\s*\n-+\n((?s:.*?))\n-{4,}\s*\nTRANSACTIONS").unwrap());
    Some(RE.captures(status)?[1].trim().to_string())
}

/// "`shop`.`orders`" (information_schema.INNODB_LOCKS) → (shop, orders).
fn split_lock_table(lock_table: &str) -> (Option<String>, Option<String>) {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^`((?:[^`]|``)*)`\.`((?:[^`]|``)*)`").unwrap());
    match RE.captures(lock_table) {
        Some(m) => (Some(m[1].replace("``", "`")), Some(m[2].replace("``", "`"))),
        None => (None, Some(lock_table.to_string()).filter(|t| !t.is_empty())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_table_names_are_split() {
        for (input, db, table) in [
            ("`shop`.`orders`", Some("shop"), Some("orders")),
            ("`we``ird`.`t`", Some("we`ird"), Some("t")),
            ("orders", None, Some("orders")),
            ("", None, None),
        ] {
            let (d, t) = split_lock_table(input);
            assert_eq!((d.as_deref(), t.as_deref()), (db, table), "{input}");
        }
    }

    #[test]
    fn the_deadlock_section_ends_before_the_transactions() {
        let status = "------\nLATEST DETECTED DEADLOCK\n------\n2026 *** (1)\n---\nx\n------------\nTRANSACTIONS\n------------\ny\n";
        assert_eq!(latest_deadlock(status).as_deref(), Some("2026 *** (1)\n---\nx"));
        assert_eq!(latest_deadlock("no deadlock\n------------\nTRANSACTIONS"), None);
    }
}
