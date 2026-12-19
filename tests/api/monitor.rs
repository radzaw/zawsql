//! The live monitor.

use crate::support::with_db;
use serde_json::json;
use std::time::Duration;
use zawsql::server_monitor::OWN_STATEMENTS;

#[test]
fn sample_has_counters_variables_and_active_queries_and_is_not_logged() {
    with_db(async |t| {
        let sid = t.connect(&t.profile_id).await; // own session: its long query must show up as active
        let path = format!("/s/{sid}/exec");
        let sleeping = t.app.post(&path, json!({"statements": ["SELECT SLEEP(3) AS zawsql_monitor_probe"]}));
        let sample = async {
            tokio::time::sleep(Duration::from_millis(800)).await;
            t.get("/monitor").await
        };
        let (slept, r) = tokio::join!(sleeping, sample);
        slept.expect();
        assert!(r.log().is_empty()); // polled every few seconds; must not flood the SQL log
        let s = r.expect();

        let status = &s["status"];
        for key in [
            "Uptime",
            "Questions",
            "Com_select",
            "Threads_connected",
            "Threads_running",
            "Bytes_received",
            "Bytes_sent",
            "Handler_read_key",
            "Handler_write",
            "Innodb_buffer_pool_pages_total",
        ] {
            assert!(status[key].as_i64().is_some_and(|v| v >= 0), "{key}");
        }
        // MySQL still has the InnoDB row counters; MariaDB dropped them (the UI falls back to Handler_*).
        assert_eq!(status.get("Innodb_rows_read").is_some(), !t.is_mariadb);
        assert!(status["Threads_connected"].as_i64().unwrap() >= 2);
        assert!(s["variables"]["max_connections"].as_str().unwrap().parse::<i64>().unwrap() > 0);
        assert!(s["t"].as_i64().unwrap() > 1_700_000_000_000);

        let columns = s["active"]["columns"].as_array().unwrap();
        let query = columns.iter().position(|c| c["name"] == "Query").unwrap();
        let queries: Vec<_> = s["active"]["rows"].as_array().unwrap().iter().map(|r| r[query].as_str().unwrap_or_default()).collect();
        assert!(queries.iter().any(|q| q.contains("zawsql_monitor_probe")), "{queries:?}");
        assert!(!queries.iter().any(|q| q.contains("information_schema.PROCESSLIST"))); // its own query is excluded
        t.app.post(&format!("/s/{sid}/disconnect"), json!({})).await.expect();
    });
}

#[test]
fn counters_increase_between_samples() {
    with_db(async |t| {
        let a = t.get("/monitor").await.expect();
        t.exec(&["SELECT 1", "SELECT 2", "SELECT 3", "SELECT 4", "SELECT 5"]).await;
        let b = t.get("/monitor").await.expect();
        let increase = |name: &str| b["status"][name].as_i64().unwrap() - a["status"][name].as_i64().unwrap();
        // 5 SELECTs plus the monitor's own statements; Questions counts every client statement.
        assert!(increase("Questions") >= 5 + OWN_STATEMENTS);
        assert!(increase("Com_select") >= 5);
    });
}
