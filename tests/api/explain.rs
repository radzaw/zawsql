//! Visual EXPLAIN.

use crate::support::{Reply, TestDb, with_db};
use serde_json::{Value, json};

async fn explain(t: &TestDb, sid: &str, sql: &str, analyze: bool) -> Reply {
    t.app.post(&format!("/s/{sid}/explain"), json!({"sql": sql, "database": t.db, "analyze": analyze})).await
}

#[test]
fn json_plan_tabular_explain_and_optimizer_notes() {
    with_db(async |t| {
        let sql = "-- top customers\nEXPLAIN SELECT c.name, COUNT(*) FROM orders o JOIN customers c ON c.id = o.customer_id GROUP BY c.name;";
        let r = explain(t, &t.sid, sql, false).await.expect();
        let statement = r["statement"].as_str().unwrap(); // comment, EXPLAIN and ";" removed
        assert!(statement.starts_with("SELECT c.name") && statement.ends_with("c.name"));
        let plan: Value = serde_json::from_str(r["json"].as_str().unwrap()).unwrap();
        assert!(!plan["query_block"]["select_id"].is_null());
        assert!(r["table"]["columns"].as_array().unwrap().iter().any(|c| c["name"] == "type"));
        assert_eq!(r["table"]["rows"].as_array().unwrap().len(), 2);
        assert_eq!((&r["canAnalyze"], &r["analyzed"]), (&json!(true), &json!(false)));
        assert_eq!(r["server"], if t.is_mariadb { "mariadb" } else { "mysql" });
        assert_eq!(r["database"], json!(t.db));
        if !t.is_mariadb {
            // MySQL adds the rewritten query as Note 1003.
            assert!(r["notes"].as_array().unwrap().iter().any(|n| n["code"] == "1003"));
        }
    });
}

#[test]
fn analyze_measures_selects_and_is_refused_for_changes() {
    with_db(async |t| {
        let r = explain(t, &t.sid, "SELECT * FROM orders WHERE total > 10", true).await.expect();
        assert_eq!(r["analyzed"], true);
        if t.is_mariadb {
            assert!(r["json"].as_str().unwrap().contains("r_rows")); // measured values inside the JSON plan
        } else {
            assert!(r["analyzeTree"].as_str().unwrap().contains("actual time="));
        }

        let before = t.scalar("SELECT COUNT(*) FROM logs").await;
        let refused = explain(t, &t.sid, "DELETE FROM logs WHERE level > 0", true).await;
        assert!(refused.expect_error().contains("only available for SELECT"));
        // Explaining (without analyze) a DELETE shows its plan and changes nothing.
        let plain = explain(t, &t.sid, "DELETE FROM logs WHERE level > 0", false).await.expect();
        assert_eq!(plain["canAnalyze"], false);
        assert_eq!(t.scalar("SELECT COUNT(*) FROM logs").await, before);
    });
}

#[test]
fn only_explainable_statements_and_read_only_sessions_can_explain() {
    with_db(async |t| {
        assert!(explain(t, &t.sid, "DROP TABLE customers", false).await.expect_error().contains("can be explained"));
        assert!(explain(t, &t.sid, "SELECT 1; DROP TABLE customers", false).await.expect_error().contains("single statement"));
        assert!(!explain(t, &t.sid, "  ;  ", false).await.ok());
        assert!(t.scalar("SELECT COUNT(*) FROM customers").await.is_some());

        // Read-only sessions explain (and analyze) SELECTs; the server refuses EXPLAIN of changes in a read-only transaction.
        let sid = t.connect(&t.save_session(json!({"name": "RO explain", "readOnly": true})).await).await;
        explain(t, &sid, "SELECT * FROM customers WHERE id = 1", false).await.expect();
        explain(t, &sid, "SELECT * FROM customers", true).await.expect();
        let change = explain(t, &sid, "UPDATE customers SET name = 'x' WHERE id = 1", false).await;
        assert!(change.expect_error().contains("read-only"));
    });
}
