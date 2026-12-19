//! One sample of server activity for the live monitor: selected global status counters, a few variables and the
//! currently active queries. Polled every few seconds, so nothing is written to the SQL log.

use crate::db::Conn;
use crate::error::Result;
use crate::server_info::pairs;
use crate::util;
use crate::values::{ResultSet, quote};
use serde_json::{Map, Value, json};

/// Statements one sample executes; the UI subtracts them so the monitor doesn't inflate "queries per second".
pub const OWN_STATEMENTS: i64 = 3;

const STATUS_NAMES: &str = "\
Uptime Questions Com_select Com_insert Com_update Com_delete Com_replace \
Threads_connected Threads_running Max_used_connections Connections \
Bytes_received Bytes_sent Slow_queries Aborted_connects Aborted_clients \
Created_tmp_disk_tables Created_tmp_tables Select_full_join \
Innodb_buffer_pool_read_requests Innodb_buffer_pool_reads \
Innodb_buffer_pool_pages_total Innodb_buffer_pool_pages_free Innodb_buffer_pool_pages_dirty \
Innodb_rows_read Innodb_rows_inserted Innodb_rows_updated Innodb_rows_deleted Innodb_row_lock_waits";

/// Engine-independent row counters; MariaDB has dropped Innodb_rows_*, so the UI falls back to these.
const HANDLER_STATUS_NAMES: &str = "\
Handler_read_first Handler_read_key Handler_read_last Handler_read_next Handler_read_prev \
Handler_read_rnd Handler_read_rnd_next Handler_write Handler_update Handler_delete";

const VARIABLE_NAMES: &str = "max_connections innodb_buffer_pool_size long_query_time slow_query_log";

const ACTIVE_QUERIES: &str = "\
SELECT ID AS Id, USER AS User, HOST AS Host, DB AS Db, COMMAND AS Command, TIME AS Time, STATE AS State, LEFT(INFO, 500) AS Query
FROM information_schema.PROCESSLIST
WHERE COMMAND NOT IN ('Sleep', 'Daemon', 'Binlog Dump', 'Binlog Dump GTID') AND ID <> CONNECTION_ID()
ORDER BY TIME DESC LIMIT 25";

fn sql_list<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names.map(|n| quote(n, false)).collect::<Vec<_>>().join(", ")
}

pub async fn sample(c: &mut Conn) -> Result<Value> {
    let names = sql_list(STATUS_NAMES.split(' ').chain(HANDLER_STATUS_NAMES.split(' ')));
    let rows = c.rows(None, &format!("SHOW GLOBAL STATUS WHERE Variable_name IN ({names})"), &[]).await?;
    let status: Map<String, Value> = rows.iter().filter_map(|r| Some((r.str("Variable_name"), r.num::<i64>("Value")?.into()))).collect();
    let t = util::now_ms();
    let names = sql_list(VARIABLE_NAMES.split(' '));
    let variables = pairs(c.rows(None, &format!("SHOW GLOBAL VARIABLES WHERE Variable_name IN ({names})"), &[]).await?);
    let active = match c.query(None, ACTIVE_QUERIES, &[]).await {
        Err(e) if e.is_db() => ResultSet::default(), // no PROCESS privilege / table unavailable: charts still work
        r => r?,
    };
    Ok(json!({ "t": t, "status": status, "variables": variables, "active": active, "ownStatements": OWN_STATEMENTS }))
}
