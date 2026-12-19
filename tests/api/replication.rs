//! Replication. Most of it needs a replica of the test server: ZAWSQL_TEST_REPLICA_HOST and ZAWSQL_TEST_REPLICA_PORT
//! (same user and password). Without them only the primary side is tested.

use crate::support::{TestDb, TestServer, env, with_db};
use mysql_async::prelude::Queryable;
use serde_json::{Value, json};
use std::time::Duration;

pub fn replica(t: &TestDb) -> Option<TestServer> {
    Some(TestServer {
        host: env("ZAWSQL_TEST_REPLICA_HOST")?,
        port: env("ZAWSQL_TEST_REPLICA_PORT").map_or(3306, |p| p.parse().unwrap()),
        user: t.server.user.clone(),
        password: t.server.password.clone(),
    })
}

/// Connects a session to the replica and returns its sid.
pub async fn replica_session(t: &TestDb, read_only: bool) -> String {
    let r = replica(t).unwrap();
    t.connect(&t.save_session(json!({"name": "Replica", "host": r.host, "port": r.port, "readOnly": read_only})).await).await
}

async fn status(t: &TestDb, sid: &str) -> Value {
    let r = t.app.get(&format!("/s/{sid}/replication")).await;
    assert!(r.log().is_empty()); // polled: not logged
    r.expect()
}

/// Polls until the default channel satisfies `ok`.
async fn channel(t: &TestDb, sid: &str, ok: impl Fn(&Value) -> bool) -> Value {
    let mut ch = Value::Null;
    for _ in 0..100 {
        ch = status(t, sid).await["channels"][0].take();
        if ok(&ch) {
            return ch;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("channel state not reached: {ch}");
}

fn running(ch: &Value) -> bool {
    ch["ioRunning"] == "Yes" && ch["sqlRunning"] == "Yes"
}

/// Runs a statement directly on the replica; returns the first value, if any.
async fn on_replica(t: &TestDb, sql: &str) -> mysql_async::Result<Option<String>> {
    let r = replica(t).unwrap();
    let mut c = r.connect(&r.user, &r.password, Some(&t.db)).await?;
    let value = c.query_first(sql).await;
    c.disconnect().await?;
    value
}

async fn wait_on_replica(t: &TestDb, sql: &str, expected: &str) {
    for _ in 0..100 {
        // An error: the table isn't there yet.
        if on_replica(t, sql).await.is_ok_and(|v| v.as_deref() == Some(expected)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("replica never returned {expected} for {sql}");
}

#[test]
fn status_describes_the_server_and_its_binary_log() {
    with_db(async |t| {
        let s = status(t, &t.sid).await;
        assert!(["standalone", "primary", "replica", "both"].contains(&s["role"].as_str().unwrap()));
        assert!(s["identity"]["serverId"].as_i64().unwrap() >= 0);
        assert_eq!(s["server"], if t.is_mariadb { "mariadb" } else { "mysql" });
        if s["identity"]["logBin"] == true {
            assert!(!s["binlog"]["file"].as_str().unwrap().is_empty());
        }
        if replica(t).is_some() {
            assert_eq!(s["role"], "primary");
            assert!(!s["connected"].as_array().unwrap().is_empty());
            assert!(!s["registered"].as_array().unwrap().is_empty());
        }
    });
}

#[test]
fn replica_status_shows_running_threads_lag_source_and_gtids() {
    with_db(async |t| {
        if replica(t).is_none() {
            return;
        }
        let sid = replica_session(t, false).await;
        let s = status(t, &sid).await;
        assert_eq!((&s["role"], &s["identity"]["readOnly"]), (&json!("replica"), &json!(true)));
        let ch = channel(t, &sid, running).await;
        assert!(ch["lagSeconds"].as_i64().unwrap() >= 0);
        assert!(!ch["sourceHost"].as_str().unwrap().is_empty());
        assert!(ch["sqlError"].is_null());

        t.exec_root("CREATE TABLE rep_probe (id INT PRIMARY KEY)").await;
        t.exec_root("INSERT INTO rep_probe VALUES (1), (2)").await;
        wait_on_replica(t, "SELECT COUNT(*) FROM rep_probe", "2").await;
        let s = status(t, &sid).await;
        let gtids = if t.is_mariadb { &s["gtid"]["slavePos"] } else { &s["channels"][0]["executedGtid"] };
        assert!(!gtids.as_str().unwrap().is_empty());
    });
}

#[test]
fn stop_start_and_a_replication_error_with_its_recovery() {
    with_db(async |t| {
        if replica(t).is_none() {
            return;
        }
        let sid = replica_session(t, false).await;
        let read_only = replica_session(t, true).await;
        let act = async |sid: &str, action: &str| t.app.post(&format!("/s/{sid}/replication/{action}"), json!({"channel": ""})).await;
        assert!(!act(&read_only, "stop").await.ok());

        let stop = act(&sid, "stop").await;
        assert!(stop.log().iter().any(|l| l.starts_with("STOP REPLICA")));
        stop.expect();
        channel(t, &sid, |ch| ch["ioRunning"] == "No" && ch["sqlRunning"] == "No").await;
        act(&sid, "start").await.expect();
        channel(t, &sid, running).await;

        // A row written directly on the replica makes the same insert from the primary fail there.
        t.exec_root("CREATE TABLE rep_conflict (id INT PRIMARY KEY, v VARCHAR(10))").await;
        wait_on_replica(t, "SELECT COUNT(*) FROM rep_conflict", "0").await;
        on_replica(t, "INSERT INTO rep_conflict VALUES (100, 'replica')").await.unwrap();
        t.exec_root("INSERT INTO rep_conflict VALUES (100, 'primary')").await;
        let broken = channel(t, &sid, |ch| ch["sqlError"].is_object()).await;
        // Fix the data on the replica and restart: the insert is applied again. Checked after that, so a failed
        // assertion doesn't leave the replica broken.
        on_replica(t, "DELETE FROM rep_conflict WHERE id = 100").await.unwrap();
        act(&sid, "start").await.expect();
        assert_eq!(broken["sqlError"]["number"], 1062);
        assert!(broken["sqlError"]["message"].as_str().unwrap().contains("Duplicate")); // the worker's error on MySQL
        assert_eq!((&broken["sqlRunning"], &broken["ioRunning"]), (&json!("No"), &json!("Yes")));
        channel(t, &sid, |ch| ch["sqlRunning"] == "Yes" && ch["sqlError"].is_null()).await;
        wait_on_replica(t, "SELECT v FROM rep_conflict WHERE id = 100", "primary").await;
    });
}

#[test]
fn skipping_the_failed_transaction_restarts_the_applier_and_keeps_the_replica_row() {
    with_db(async |t| {
        if replica(t).is_none() {
            return;
        }
        let sid = replica_session(t, false).await;
        let read_only = replica_session(t, true).await;
        let skip = async |sid: &str, transaction: Option<&str>| {
            t.app.post(&format!("/s/{sid}/replication/skip"), json!({"channel": "", "transaction": transaction})).await
        };
        channel(t, &sid, |ch| ch["sqlRunning"] == "Yes").await;
        assert!(!skip(&sid, None).await.ok()); // no error to skip

        t.exec_root("CREATE TABLE rep_skip (id INT PRIMARY KEY, v VARCHAR(10))").await;
        wait_on_replica(t, "SELECT COUNT(*) FROM rep_skip", "0").await;
        on_replica(t, "INSERT INTO rep_skip VALUES (1, 'replica')").await.unwrap();
        t.exec_root("INSERT INTO rep_skip VALUES (1, 'primary')").await;
        let broken = channel(t, &sid, |ch| ch["sqlError"].is_object()).await;
        let failed = broken["sqlError"]["transaction"].as_str();

        let refused = skip(&read_only, None).await;
        // "Show in relay log" opens the relay log where the applier stopped: the failed transaction is there.
        let (file, pos) = (broken["relayFile"].as_str().unwrap(), &broken["relayPos"]);
        let relay = t.app.get(&format!("/s/{sid}/binlog/events?log=relay&file={file}&from={pos}&limit=200")).await;
        // A transaction other than the one shown is never skipped.
        let other = if failed.is_some() { Some(skip(&sid, Some("00000000-0000-0000-0000-000000000000:1")).await) } else { None };
        let skipped = skip(&sid, failed).await;
        if !skipped.ok() {
            on_replica(t, "DELETE FROM rep_skip WHERE id = 1").await.unwrap();
            t.app.post(&format!("/s/{sid}/replication/start"), json!({"channel": ""})).await.expect();
        }

        assert!(!refused.ok());
        assert!(other.is_none_or(|r| !r.ok()));
        let relay = relay.expect();
        let infos: Vec<_> = relay["events"].as_array().unwrap().iter().map(|e| e["info"].as_str().unwrap_or_default()).collect();
        assert!(failed.is_none_or(|f| infos.iter().any(|i| i.contains(f))), "{infos:?}");
        assert!(infos.iter().any(|i| i.contains("rep_skip")), "{infos:?}");
        assert!(skipped.log().iter().any(|l| l.contains("SQL_THREAD")));
        assert_eq!(skipped.expect()["transaction"].as_str(), failed);
        channel(t, &sid, |ch| ch["sqlRunning"] == "Yes" && ch["sqlError"].is_null()).await;
        assert_eq!(on_replica(t, "SELECT v FROM rep_skip WHERE id = 1").await.unwrap().as_deref(), Some("replica"));
        // Later changes replicate again.
        t.exec_root("INSERT INTO rep_skip VALUES (2, 'primary')").await;
        wait_on_replica(t, "SELECT COUNT(*) FROM rep_skip", "2").await;
    });
}
