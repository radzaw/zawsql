//! The binary log and relay log viewer (Host tab › Binary log): the server's binary log files and replica channels'
//! relay logs, and their events with SHOW BINLOG EVENTS / SHOW RELAYLOG EVENTS. Read-only and not logged (it is
//! browsed).

use crate::db::{Conn, RowMap};
use crate::error::{Error, Result};
use crate::server_info::{first_i64, first_of, is_on, kind};
use crate::values::quote;
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_LIMIT: i64 = 5000;

/// The rows of the first statement whose syntax the server knows; none when it refuses.
async fn first_understood(c: &mut Conn, statements: &[&str]) -> Result<Vec<RowMap>> {
    for sql in statements {
        match c.rows(None, sql, &[]).await {
            Err(e) if e.db_code() == Some(1064) => {} // a newer or older form
            Err(e) if e.is_db() => break,
            r => return r,
        }
    }
    Ok(vec![])
}

/// The binary log files (with the current position) and each replica channel's relay log.
pub async fn files(c: &mut Conn) -> Result<Value> {
    let log_bin = is_on(c.scalar(None, "SELECT @@GLOBAL.log_bin", &[]).await?.as_deref());
    let format = c.scalar(None, "SELECT @@GLOBAL.binlog_format", &[]).await?;
    let mut reason = None;
    let mut files = vec![];
    let mut current = Value::Null;
    if log_bin {
        match c.rows(None, "SHOW BINARY LOGS", &[]).await {
            Err(e) if matches!(e.db_code(), Some(1227 | 1142 | 1044)) => {
                reason = Some(format!("Listing the binary logs needs the REPLICATION CLIENT (or BINLOG MONITOR / SUPER) privilege: {e}"));
            }
            r => files = r?,
        }
        let status = first_understood(c, &["SHOW BINARY LOG STATUS", "SHOW BINLOG STATUS", "SHOW MASTER STATUS"]).await?;
        if let Some(b) = status.first() {
            current = json!({ "file": first_of(b, &["File"]), "position": first_i64(b, &["Position"]) });
        }
    } else {
        reason = Some("The binary log is off on this server (log_bin = OFF), so there are no binary log events to show.".to_string());
    }
    let files: Vec<Value> = files
        .iter()
        .map(|r| {
            let encrypted = r.get("Encrypted") == Some("Yes");
            json!({ "name": first_of(r, &["Log_name"]), "size": first_i64(r, &["File_size"]), "encrypted": encrypted })
        })
        .collect();

    let statements =
        if c.is_mariadb() { ["SHOW ALL REPLICAS STATUS", "SHOW ALL SLAVES STATUS"] } else { ["SHOW REPLICA STATUS", "SHOW SLAVE STATUS"] };
    let relay: Vec<Value> = first_understood(c, &statements)
        .await?
        .iter()
        .map(|r| {
            json!({
                "channel": first_of(r, &["Channel_Name", "Connection_name"]).unwrap_or_default(),
                "file": first_of(r, &["Relay_Log_File"]),
                "position": first_i64(r, &["Relay_Log_Pos"]),
                "sourceFile": first_of(r, &["Relay_Source_Log_File", "Relay_Master_Log_File"]),
                "sourcePosition": first_i64(r, &["Exec_Source_Log_Pos", "Exec_Master_Log_Pos"]),
            })
        })
        .collect();
    Ok(json!({ "server": kind(c), "logBin": log_bin, "format": format, "reason": reason, "files": files, "current": current, "relay": relay }))
}

/// The SHOW BINLOG / RELAYLOG EVENTS statement for one page. `channel` names a replica channel (a connection on
/// MariaDB) and only counts for the relay log.
fn events_sql(mariadb: bool, relay: bool, file: &str, from: i64, limit: i64, channel: &str) -> String {
    let channel = (relay && !channel.is_empty()).then(|| quote(channel, false));
    let mut sql = match &channel {
        _ if !relay => "SHOW BINLOG EVENTS".to_string(),
        Some(c) if mariadb => format!("SHOW RELAYLOG {c} EVENTS"),
        _ => "SHOW RELAYLOG EVENTS".to_string(),
    };
    if !file.is_empty() {
        sql += &format!(" IN {}", quote(file, false));
    }
    if from > 0 {
        sql += &format!(" FROM {from}");
    }
    sql += &format!(" LIMIT {limit}");
    if let Some(c) = channel.filter(|_| !mariadb) {
        sql += &format!(" FOR CHANNEL {c}");
    }
    sql
}

/// Which events to read: up to `limit` from `from` (an event's start position; 0 or 4 = the file's start).
#[derive(Deserialize)]
pub struct EventsQuery {
    /// "binary" (also when missing) or "relay".
    log: Option<String>,
    file: Option<String>,
    from: Option<i64>,
    limit: Option<i64>,
    channel: Option<String>,
}

/// One page of events. One more event is read to learn where the next page starts: in a relay log, End_log_pos is
/// the source's position, not the relay log's.
pub async fn events(c: &mut Conn, q: &EventsQuery) -> Result<Value> {
    let relay = match q.log.as_deref() {
        None | Some("binary") => false,
        Some("relay") => true,
        Some(other) => return Err(Error::api(format!("Unknown log: {other}"))),
    };
    let limit = q.limit.unwrap_or(500).clamp(1, MAX_LIMIT);
    let file = q.file.as_deref().unwrap_or_default();
    let sql = events_sql(c.is_mariadb(), relay, file, q.from.unwrap_or(0), limit + 1, q.channel.as_deref().unwrap_or_default());
    let mut rows = c.rows(None, &sql, &[]).await.map_err(|e| match e.db_code() {
        Some(1220) => Error::api(format!(
            "The log can't be read from this position: {e}. Start at an event's position (the Position column), or at the start of the file."
        )),
        Some(1227 | 1142 | 1044) => {
            Error::api(format!("Reading the log needs the REPLICATION SLAVE (or BINLOG MONITOR / REPLICATION CLIENT) privilege: {e}"))
        }
        Some(_) => Error::api(e.to_string()),
        None => e,
    })?;
    let next = rows.get(limit as usize).and_then(|r| first_i64(r, &["Pos"]));
    rows.truncate(limit as usize);
    let events: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "file": first_of(r, &["Log_name"]),
                "pos": first_i64(r, &["Pos"]),
                "type": first_of(r, &["Event_type"]),
                "serverId": first_i64(r, &["Server_id"]),
                "endPos": first_i64(r, &["End_log_pos"]),
                "info": first_of(r, &["Info"]),
            })
        })
        .collect();
    let file = rows.first().and_then(|r| first_of(r, &["Log_name"])).or(q.file.as_deref());
    Ok(json!({ "sql": sql, "file": file, "events": events, "next": next }))
}

#[cfg(test)]
mod tests {
    use super::events_sql;

    #[test]
    fn events_statements_for_mysql_and_mariadb() {
        for ((mariadb, relay, file, from, limit, channel), expected) in [
            ((false, false, "", 0, 11, ""), "SHOW BINLOG EVENTS LIMIT 11"),
            ((false, false, "binlog.000002", 157, 501, "ignored"), "SHOW BINLOG EVENTS IN 'binlog.000002' FROM 157 LIMIT 501"),
            ((false, true, "r.000003", 4, 10, "eu"), "SHOW RELAYLOG EVENTS IN 'r.000003' FROM 4 LIMIT 10 FOR CHANNEL 'eu'"),
            ((false, true, "r.000003", 0, 10, ""), "SHOW RELAYLOG EVENTS IN 'r.000003' LIMIT 10"),
            ((true, true, "r.000003", 0, 10, "eu"), "SHOW RELAYLOG 'eu' EVENTS IN 'r.000003' LIMIT 10"),
            ((false, false, "it's", 0, 1, ""), "SHOW BINLOG EVENTS IN 'it''s' LIMIT 1"),
        ] {
            assert_eq!(events_sql(mariadb, relay, file, from, limit, channel), expected);
        }
    }
}
