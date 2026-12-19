//! Table maintenance (CHECK, ANALYZE, CHECKSUM, OPTIMIZE, REPAIR).

use crate::support::{Reply, TestDb, with_db};
use serde_json::json;

async fn run(t: &TestDb, sid: &str, op: &str, tables: &[&str], options: &[&str]) -> Reply {
    t.app.post(&format!("/s/{sid}/maintenance"), json!({"db": t.db, "tables": tables, "op": op, "options": options})).await
}

/// The result's rows, with NULL as "".
async fn rows(t: &TestDb, sid: &str, op: &str, tables: &[&str], options: &[&str]) -> Vec<Vec<String>> {
    let r = run(t, sid, op, tables, options).await.expect();
    let row = |r: &serde_json::Value| r.as_array().unwrap().iter().map(|v| v.as_str().unwrap_or_default().to_string()).collect();
    r["rows"].as_array().unwrap().iter().map(row).collect()
}

#[test]
fn check_analyze_and_optimize_report_per_table_status() {
    with_db(async |t| {
        let check = rows(t, &t.sid, "check", &["customers", "orders"], &["MEDIUM"]).await;
        for table in [".customers", ".orders"] {
            assert!(check.iter().any(|r| r[0].ends_with(table) && r[1..] == ["check", "status", "OK"]), "{check:?}");
        }
        let analyze = rows(t, &t.sid, "analyze", &["customers"], &[]).await;
        assert!(analyze.iter().any(|r| r[1] == "analyze" && r[2] == "status"));

        // InnoDB answers OPTIMIZE with a note ("recreate + analyze") followed by status OK.
        let before = t.scalar("SELECT COUNT(*) FROM logs").await;
        let optimize = rows(t, &t.sid, "optimize", &["logs"], &["LOCAL"]).await;
        assert!(optimize.iter().any(|r| r[1..] == ["optimize", "status", "OK"]));
        assert_eq!(t.scalar("SELECT COUNT(*) FROM logs").await, before); // data untouched
    });
}

#[test]
fn checksum_is_stable_and_repair_explains_unsupported_engines() {
    with_db(async |t| {
        let a = rows(t, &t.sid, "checksum", &["customers"], &[]).await;
        let b = rows(t, &t.sid, "checksum", &["customers"], &["EXTENDED"]).await;
        a[0][1].parse::<u64>().unwrap();
        assert_eq!(a[0][1], b[0][1]);
        let repair = rows(t, &t.sid, "repair", &["customers"], &[]).await;
        assert!(repair.iter().any(|r| r[1] == "repair")); // InnoDB: "doesn't support repair" note
    });
}

#[test]
fn read_only_sessions_may_only_check_and_checksum() {
    with_db(async |t| {
        let sid = t.connect(&t.save_session(json!({"name": "RO maint", "readOnly": true})).await).await;
        assert!(rows(t, &sid, "check", &["customers"], &[]).await.iter().any(|r| r[3] == "OK"));
        assert!(!rows(t, &sid, "checksum", &["customers"], &[]).await.is_empty());
        for op in ["analyze", "optimize", "repair"] {
            assert!(run(t, &sid, op, &["customers"], &[]).await.expect_error().contains("read-only"), "{op}");
        }
    });
}

#[test]
fn invalid_requests_never_reach_the_server() {
    with_db(async |t| {
        let r = run(t, &t.sid, "optimize", &["customers"], &["EXTENDED; DROP TABLE customers"]).await;
        assert!(!r.ok() && r.log().is_empty());
        assert_eq!(t.scalar("SELECT COUNT(*) FROM customers WHERE id <= 3").await.unwrap(), "3");
    });
}
