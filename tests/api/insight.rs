//! Slow query and lock insight, the error log and the InnoDB status.

use crate::support::{TestDb, with_db};
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Error};
use serde_json::{Value, json};
use std::time::Duration;

/// A table with rows 1 and 2 to lock.
async fn lock_table(t: &TestDb) -> String {
    let table = format!("lk_{}", &zawsql::util::new_id()[..6]);
    t.exec_root(&format!("CREATE TABLE `{table}` (id INT PRIMARY KEY, v INT) ENGINE=InnoDB")).await;
    t.exec_root(&format!("INSERT INTO `{table}` VALUES (1, 0), (2, 0)")).await;
    table
}

async fn exec(c: &mut Conn, sql: impl AsRef<str>) {
    c.query_drop(sql.as_ref()).await.unwrap();
}

/// Runs a statement that waits for a lock in the background.
fn start(mut c: Conn, sql: String) -> tokio::task::JoinHandle<(Conn, Result<(), Error>)> {
    tokio::spawn(async move {
        let r = c.query_drop(sql).await;
        (c, r)
    })
}

/// Polls the locks until `found` returns something (lock waits take a moment to appear).
async fn locks<T>(t: &TestDb, found: impl Fn(&Value) -> Option<T>) -> (Value, T) {
    let mut r = Value::Null;
    for _ in 0..50 {
        let reply = t.get("/insight/locks").await;
        assert!(reply.log().is_empty()); // polled: never logged
        r = reply.expect();
        if let Some(f) = found(&r) {
            return (r, f);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("condition not reached: {r}");
}

#[test]
fn top_queries_come_from_statement_digests_when_performance_schema_is_on() {
    with_db(async |t| {
        // The list only holds the top statements: make room for the new ones.
        let _ = t.post("/insight/reset", json!({})).await;
        for i in 0..3 {
            t.exec(&[&format!("SELECT id AS zs_insight_probe FROM customers WHERE id > {i}")]).await;
        }
        let res = t.get("/insight/queries").await;
        assert!(res.log().is_empty());
        let r = res.expect();
        assert!(r["slowLog"]["longQueryTime"].is_number());
        if r["available"] == false {
            // MariaDB ships with performance_schema off: explain instead of an empty list.
            assert!(r["reason"].as_str().unwrap().contains("performance_schema"));
            return;
        }
        let find = |r: &Value, text: &str| r["rows"].as_array().unwrap().iter().find(|x| x["text"].as_str().unwrap().contains(text)).cloned();
        let probe = find(&r, "zs_insight_probe").unwrap();
        assert!(probe["count"].as_f64().unwrap() >= 3.0 && probe["totalMs"].as_f64().unwrap() > 0.0);
        assert_eq!(probe["schema"], t.db);
        assert!(find(&r, "events_statements_summary_by_digest").is_none());

        let read_only = t.connect(&t.save_session(json!({"name": "RO insight", "readOnly": true})).await).await;
        assert!(!t.app.post(&format!("/s/{read_only}/insight/reset"), json!({})).await.ok());
        t.post("/insight/reset", json!({})).await.expect();
        assert!(find(&t.get("/insight/queries").await.expect(), "zs_insight_probe").is_none());
    });
}

#[test]
fn row_lock_waits_show_who_blocks_whom_and_open_transactions() {
    with_db(async |t| {
        let table = lock_table(t).await;
        let (mut a, mut b) = (t.root().await, t.root().await);
        let (a_id, b_id) = (a.id(), b.id());
        exec(&mut a, "START TRANSACTION").await;
        exec(&mut a, format!("UPDATE `{table}` SET v = 1 WHERE id = 1")).await;
        exec(&mut b, "SET SESSION innodb_lock_wait_timeout = 30").await;
        let blocked = start(b, format!("UPDATE `{table}` SET v = 2 WHERE id = 1"));

        let (r, w) = locks(t, |r| r["waits"].as_array().unwrap().iter().find(|w| w["table"] == table).cloned()).await;
        assert_eq!(w["db"], t.db);
        assert_eq!((&w["waiting"]["thread"], &w["blocking"]["thread"]), (&json!(b_id), &json!(a_id)));
        assert!(w["waiting"]["query"].as_str().unwrap().contains("SET v = 2"));
        assert_eq!(w["blocking"]["command"], "Sleep"); // idle in transaction
        assert!(w["waiting"]["mode"].as_str().unwrap().contains('X'));
        let trx = r["transactions"].as_array().unwrap().iter().find(|x| x["thread"] == a_id).unwrap();
        assert!(trx["rowsLocked"].as_i64().unwrap() >= 1);
        assert!(trx["query"].is_null());

        // Killing the blocker (as the UI's Kill button does) lets the waiting update through.
        t.post("/kill", json!({"id": a_id})).await.expect();
        blocked.await.unwrap().1.unwrap();
        assert_eq!(t.scalar(&format!("SELECT v FROM `{table}` WHERE id = 1")).await.as_deref(), Some("2"));
    });
}

#[test]
fn metadata_lock_waits_and_the_latest_deadlock() {
    with_db(async |t| {
        let table = lock_table(t).await;
        let (mut a, mut c) = (t.root().await, t.root().await);
        let (a_id, c_id) = (a.id(), c.id());
        exec(&mut a, "START TRANSACTION").await;
        exec(&mut a, format!("SELECT * FROM `{table}`")).await;
        exec(&mut c, "SET SESSION lock_wait_timeout = 30").await;
        let alter = start(c, format!("ALTER TABLE `{table}` ADD COLUMN x INT"));
        let (_, m) = locks(t, |r| r["metadata"].as_array().unwrap().iter().find(|m| m["waiting"]["thread"] == c_id).cloned()).await;
        if !t.is_mariadb {
            // MySQL names the holder; MariaDB (without the metadata_lock_info plugin) only the waiter.
            assert_eq!((&m["name"], &m["blocking"]["thread"]), (&json!(table), &json!(a_id)));
        }
        exec(&mut a, "ROLLBACK").await;
        alter.await.unwrap().1.unwrap();

        // A deadlock: each transaction waits for the row the other one holds.
        let mut b = t.root().await;
        exec(&mut a, "START TRANSACTION").await;
        exec(&mut b, "START TRANSACTION").await;
        exec(&mut a, format!("UPDATE `{table}` SET v = 10 WHERE id = 1")).await;
        exec(&mut b, format!("UPDATE `{table}` SET v = 20 WHERE id = 2")).await;
        let first = start(a, format!("UPDATE `{table}` SET v = 11 WHERE id = 2"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let second = b.query_drop(format!("UPDATE `{table}` SET v = 21 WHERE id = 1")).await;
        let (mut a, first) = first.await.unwrap();
        let deadlocks = [first, second].iter().filter(|r| matches!(r, Err(Error::Server(e)) if e.code == 1213)).count();
        assert_eq!(deadlocks, 1);
        exec(&mut a, "ROLLBACK").await;
        exec(&mut b, "ROLLBACK").await;
        let r = t.get("/insight/locks").await.expect();
        let deadlock = r["deadlock"].as_str().unwrap();
        assert!(deadlock.contains("WE ROLL BACK TRANSACTION") && deadlock.contains(&table), "{deadlock}");
    });
}

#[test]
fn slow_log_table_entries() {
    with_db(async |t| {
        let on = t.scalar("SELECT @@GLOBAL.slow_query_log").await.unwrap();
        let output = t.scalar("SELECT @@GLOBAL.log_output").await.unwrap();
        t.exec_root("SET GLOBAL log_output = 'TABLE', GLOBAL slow_query_log = 1").await;
        let mut c = t.root().await;
        exec(&mut c, "SET SESSION long_query_time = 0").await;
        exec(&mut c, "SELECT SLEEP(0.05) AS zs_slow_probe").await;
        let r = t.get("/insight/slowlog?limit=200").await;
        t.exec_root(&format!("SET GLOBAL slow_query_log = {on}, GLOBAL log_output = '{output}'")).await;

        let r = r.expect();
        assert_eq!((&r["settings"]["toTable"], &r["settings"]["enabled"]), (&json!(true), &json!(true)));
        let query = r["log"]["columns"].as_array().unwrap().iter().position(|c| c["name"] == "Query").unwrap();
        assert!(r["log"]["rows"].as_array().unwrap().iter().any(|row| row[query].as_str().unwrap().contains("zs_slow_probe")));
    });
}

#[test]
fn error_log_is_read_or_explained() {
    with_db(async |t| {
        let r = t.get("/errorlog?limit=50").await.expect();
        assert!(r["file"].is_string());
        if t.is_mariadb {
            assert_eq!(r["available"], false);
            assert!(r["reason"].as_str().unwrap().contains("MariaDB"));
            return;
        }
        assert_eq!(r["available"], true, "{}", r["reason"]);
        let rows = r["rows"].as_array().unwrap();
        assert!((1..=50).contains(&rows.len())); // a running server has logged at least its start-up
        assert!(rows.iter().any(|x| x["prio"] == "System"));
        assert!(r["now"].is_string());
    });
}

#[test]
fn innodb_status_text_is_returned() {
    with_db(async |t| {
        let r = t.get("/innodb").await.expect();
        let status = r["status"].as_str().unwrap();
        assert!(status.contains("TRANSACTIONS") && status.contains("BUFFER POOL AND MEMORY"));
    });
}
