//! Read-only sessions, also against statements the lexical guard reads differently than the server: backslashes under
//! NO_BACKSLASH_ESCAPES and MariaDB's /*M! */ executable comments. The Data tab's filter runs on the metadata
//! connection, which isn't READ ONLY on the server, so there the guard is the only layer.

use crate::support::{Reply, TestDb, with_db};
use serde_json::{Value, json};

async fn read_only_session(t: &TestDb) -> String {
    t.connect(&t.save_session(json!({"name": "RO", "readOnly": true})).await).await
}

async fn create_victim(t: &TestDb) {
    t.exec_root("CREATE TABLE IF NOT EXISTS ro_victim (id INT PRIMARY KEY)").await;
    t.exec_root("REPLACE INTO ro_victim VALUES (1)").await;
}

async fn victim_rows(t: &TestDb) -> String {
    t.scalar("SELECT COUNT(*) FROM ro_victim").await.unwrap()
}

async fn filter(t: &TestDb, sid: &str, filter: &str) -> Reply {
    let query = [("db", t.db.as_str()), ("table", "ro_victim"), ("limit", "10"), ("where", filter)];
    let url = reqwest::Url::parse_with_params("http://x/", query).unwrap();
    t.app.get(&format!("/s/{sid}/data?{}", url.query().unwrap())).await
}

async fn exec(t: &TestDb, sid: &str, statements: &[&str]) -> Value {
    t.app.post(&format!("/s/{sid}/exec"), json!({"statements": statements, "database": t.db})).await.expect()
}

#[test]
fn changes_are_blocked_at_both_layers() {
    with_db(async |t| {
        let sid = read_only_session(t).await;
        let before = t.scalar("SELECT COUNT(*) FROM logs").await;
        let ok = exec(t, &sid, &["SELECT COUNT(*) FROM customers", "SHOW CREATE TABLE customers"]).await;
        assert_eq!(ok["errors"], json!([]));

        for sql in [
            "DELETE FROM logs",
            "DROP TABLE logs",
            "SET SESSION TRANSACTION READ WRITE",
            "SELECT 1; DELETE FROM logs",
            "/*!40101 DELETE FROM logs */",
        ] {
            let r = exec(t, &sid, &[sql]).await;
            // Blocked by the app, never sent.
            assert_eq!((r["errors"].as_array().unwrap().len(), &r["errors"][0]["code"]), (1, &json!(0)), "{sql}");
        }
        // Second layer: the server itself refuses the write hidden inside a function.
        let hidden = exec(t, &sid, &["SELECT sneaky()"]).await;
        assert_eq!((hidden["errors"].as_array().unwrap().len(), &hidden["errors"][0]["code"]), (1, &json!(1792)));

        let op = json!({"op": "delete", "original": {"msg": "bye", "level": "2", "at": null}});
        let rows = t.app.post(&format!("/s/{sid}/rows"), json!({"db": t.db, "table": "logs", "ops": [op]})).await;
        assert!(rows.expect_error().contains("read-only"));
        assert!(!t.app.get(&format!("/s/{sid}/datagen?db={}&table=logs", t.db)).await.ok());
        assert_eq!(t.scalar("SELECT COUNT(*) FROM logs").await, before);
    });
}

#[test]
fn session_info_reports_color_and_production() {
    with_db(async |t| {
        let sid = t.connect(&t.save_session(json!({"name": "Prod", "production": true, "color": "#d13438"})).await).await;
        let info = t.app.get(&format!("/s/{sid}/info")).await.expect();
        assert_eq!((&info["production"], &info["color"], &info["readOnly"]), (&json!(true), &json!("#d13438"), &json!(false)));
    });
}

#[test]
fn a_backslash_before_a_quote_cannot_hide_a_statement_under_no_backslash_escapes() {
    with_db(async |t| {
        create_victim(t).await;
        let mode = t.scalar("SELECT @@GLOBAL.sql_mode").await.unwrap();
        t.exec_root("SET GLOBAL sql_mode = CONCAT(@@GLOBAL.sql_mode, ',NO_BACKSLASH_ESCAPES')").await;
        let sid = read_only_session(t).await;
        filter(t, &sid, r"'\'); DELETE FROM ro_victim; -- '").await;
        let victims = victim_rows(t).await;
        let hidden = exec(t, &sid, &[r"SELECT '\'; SET GLOBAL max_connections = 77; -- '"]).await;
        let max_connections = t.scalar("SELECT @@GLOBAL.max_connections").await.unwrap();
        // Backslashes in ordinary strings still work.
        let ok = exec(t, &sid, &[r"SELECT 'C:\dir\' AS p"]).await;
        // Before anything can fail: other tests need the mode back.
        t.exec_root(&format!("SET GLOBAL sql_mode = '{mode}'")).await;
        assert_eq!(victims, "1");
        assert_ne!(max_connections, "77");
        assert!(hidden.to_string().contains("not allowed in read-only mode"));
        assert_eq!(ok["resultSets"][0]["rows"], json!([[r"C:\dir\"]]));
    });
}

#[test]
fn mariadb_executable_comments_are_refused() {
    with_db(async |t| {
        create_victim(t).await;
        let sid = read_only_session(t).await;
        let before = t.scalar("SELECT @@GLOBAL.max_connections").await;
        filter(t, &sid, "1 /*M!); DELETE FROM ro_victim; -- */").await;
        assert_eq!(victim_rows(t).await, "1");
        exec(t, &sid, &["SELECT 1 /*M!100000 ; SET GLOBAL max_connections = 78 */"]).await;
        assert_eq!(t.scalar("SELECT @@GLOBAL.max_connections").await, before);
        // MariaDB runs the comment even in a READ ONLY transaction: this would write a file on the server.
        let outfile = exec(t, &sid, &[&format!("SELECT 1 /*M! INTO OUTFILE '/tmp/zawsql_ro_{}' */", t.suffix())]).await;
        assert!(outfile.to_string().contains("Executable comments"));
    });
}
