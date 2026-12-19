//! Running statements, editing rows in the grid, and SQL dumps.

use crate::support::{Reply, TOKEN, TestDb, with_db};
use mysql_async::prelude::Queryable;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// A customer's values by column name.
async fn customer(t: &TestDb, id: i64) -> Value {
    let d = t.get(&format!("/data?db={}&table=customers&where=id%20%3D%20{id}", t.db)).await.expect();
    let names = d["columns"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap().to_string());
    names.zip(d["rows"][0].as_array().unwrap().iter().cloned()).collect::<serde_json::Map<_, _>>().into()
}

async fn edit(t: &TestDb, table: &str, op: Value) -> Reply {
    t.post("/rows", json!({"db": t.db, "table": table, "ops": [op]})).await
}

/// The log line's entry in `logTimes` or `logMs`.
fn of_line(r: &Reply, list: &str, sql: &str) -> Value {
    let i = r.log().iter().position(|l| *l == sql).unwrap();
    r.0[list][i].clone()
}

#[test]
fn each_logged_statement_has_the_time_it_was_sent() {
    with_db(async |t| {
        let before = zawsql::util::now_ms();
        let r = t.post("/exec", json!({"statements": ["SELECT 1", "DO SLEEP(0.3)", "SELECT 2"], "database": t.db})).await;
        let after = zawsql::util::now_ms();
        assert!(r.ok());
        let times: Vec<i64> = r.0["logTimes"].as_array().unwrap().iter().map(|t| t.as_i64().unwrap()).collect();
        assert_eq!(times.len(), r.log().len());
        assert!(times.iter().all(|ms| (before - 5..=after + 5).contains(ms)));
        assert!(times.is_sorted());
        // Logged as each statement is sent: SELECT 2 comes after the sleep, not at the end of the request.
        let at = |sql| of_line(&r, "logTimes", sql).as_i64().unwrap();
        assert!((250..5000).contains(&(at("SELECT 2") - at("DO SLEEP(0.3)"))));
        assert!((0..250).contains(&(at("DO SLEEP(0.3)") - at("SELECT 1"))));
    });
}

#[test]
fn each_logged_statement_says_how_long_it_took() {
    with_db(async |t| {
        let statements = ["SELECT 1", "DO SLEEP(0.4)", "SELECT * FROM no_such_table"];
        let r = t.post("/exec", json!({"statements": statements, "database": t.db, "stopOnError": false})).await;
        assert!(r.ok());
        let ms = |sql| of_line(&r, "logMs", sql).as_f64().unwrap();
        assert!((0.0..300.0).contains(&ms("SELECT 1")));
        assert!((380.0..5000.0).contains(&ms("DO SLEEP(0.4)")));
        ms("SELECT * FROM no_such_table"); // failed statements are timed too
        for (i, line) in r.log().iter().enumerate().filter(|(_, l)| l.starts_with("/*")) {
            assert!(r.0["logMs"][i].is_null(), "{line}");
        }
        // Statements run by the app itself (here the Data tab's) are timed as well.
        let d = t.get(&format!("/data?db={}&table=customers", t.db)).await;
        let select = d.log().iter().position(|l| l.starts_with("SELECT")).unwrap();
        assert!(d.0["logMs"][select].is_number());
    });
}

#[test]
fn updates_inserts_and_deletes_rows() {
    with_db(async |t| {
        t.exec_root("INSERT INTO customers (id, name) VALUES (100, 'Edit me')").await;
        let op = json!({"op": "update", "original": customer(t, 100).await, "values": {"email": "e@x.org", "balance": "7.5"}});
        let updated = edit(t, "customers", op).await.expect();
        assert_eq!(updated[0]["row"][3], "7.50");
        assert_eq!(t.scalar("SELECT email FROM customers WHERE id = 100").await.unwrap(), "e@x.org");

        let op = json!({"op": "insert", "values": {"name": "New", "avatar": "0x0102", "is_vip": "1"}});
        let inserted = edit(t, "customers", op).await.expect()[0].clone();
        let row = &inserted["row"];
        assert_eq!((&row[1], &row[5], &row[6]), (&json!("New"), &json!("0x0102"), &json!("1")));
        assert_eq!(row[4], "active"); // server default read back
        let id = inserted["insertId"].as_i64().unwrap();

        let deleted = edit(t, "customers", json!({"op": "delete", "original": customer(t, id).await})).await.expect();
        assert_eq!((&deleted[0]["affected"], &deleted[0]["row"]), (&json!(1), &json!(null)));
        assert_eq!(t.scalar(&format!("SELECT COUNT(*) FROM customers WHERE id = {id}")).await.unwrap(), "0");
        t.exec_root("DELETE FROM customers WHERE id = 100").await;
        assert!(edit(t, "customers", json!({"op": "truncate"})).await.expect_error().contains("Unknown row operation"));
        assert!(edit(t, "v_orders", json!({"op": "insert"})).await.expect_error().contains("Views are read-only"));
    });
}

#[test]
fn a_row_of_defaults_and_names_like_parameters_can_be_inserted() {
    with_db(async |t| {
        t.exec_root("CREATE TABLE `odd``@p0` (id INT AUTO_INCREMENT PRIMARY KEY, `@p1` VARCHAR(20) DEFAULT 'x', b BIT(4))").await;
        let r = edit(t, "odd`@p0", json!({"op": "insert"})).await.expect();
        assert_eq!(r, json!([{"affected": 1, "insertId": 1, "row": ["1", "x", null]}]));
        let r = edit(t, "odd`@p0", json!({"op": "insert", "values": {"@p1": "it's @p0 \\", "b": "b'101'"}})).await.expect();
        assert_eq!(r[0]["row"], json!(["2", "it's @p0 \\", "5"]));
    });
}

#[test]
fn tables_without_key_change_exactly_one_row_and_stale_edits_fail() {
    with_db(async |t| {
        t.exec_root("CREATE TABLE dupes (msg VARCHAR(10), n INT)").await;
        t.exec_root("INSERT INTO dupes VALUES ('same', 1), ('same', 1)").await;
        let r = edit(t, "dupes", json!({"op": "update", "original": {"msg": "same", "n": "1"}, "values": {"msg": "changed"}})).await.expect();
        assert_eq!(r[0]["affected"], 1);
        assert_eq!(t.scalar("SELECT COUNT(*) FROM dupes WHERE msg = 'changed'").await.unwrap(), "1");
        let stale = edit(t, "dupes", json!({"op": "update", "original": {"msg": "gone", "n": "1"}, "values": {"msg": "x"}})).await;
        assert!(stale.expect_error().contains("No row was affected"));
    });
}

#[test]
fn exec_returns_multiple_result_sets_and_tracks_the_database() {
    with_db(async |t| {
        let r = t.exec(&["SELECT 1 AS a, NULL AS b", "SET @x := 5", "SELECT @x AS x", "CALL top_customers(2)"]).await;
        let sets = r["resultSets"].as_array().unwrap();
        assert_eq!(sets.len(), 4);
        assert_eq!(sets[1]["rows"], json!([["5"]]));
        assert_eq!((&sets[3]["statement"], &r["executed"]), (&json!(3), &json!(4)));
        assert_eq!(r["database"], json!(t.db));
        // Result columns carry their source table for in-place editing of query results.
        let q = t.exec(&["SELECT id, name AS n FROM customers"]).await;
        let col = &q["resultSets"][0]["columns"][1];
        assert_eq!((&col["table"], &col["baseName"], &col["schema"]), (&json!("customers"), &json!("name"), &json!(t.db)));
        // USE in the text changes the default database; the next run goes back to the one it asks for.
        assert_eq!(t.exec(&["USE information_schema"]).await["database"], "information_schema");
        let back = t.post("/exec", json!({"statements": ["SELECT 1"], "database": t.db})).await;
        assert_eq!(back.log()[0], format!("USE `{}`", t.db));
    });
}

#[test]
fn exec_stops_at_the_first_error_and_limits_rows() {
    with_db(async |t| {
        let r = t.exec(&["SELECT 1", "SELECT * FROM does_not_exist", "SELECT 2"]).await;
        assert_eq!((r["errors"].as_array().unwrap().len(), &r["executed"]), (1, &json!(1)));
        assert_eq!((&r["errors"][0]["statement"], &r["errors"][0]["code"]), (&json!(1), &json!(1146)));

        let r = t.post("/exec", json!({"statements": ["SELECT * FROM information_schema.COLLATIONS"], "maxRows": 5})).await.expect();
        assert_eq!((r["resultSets"][0]["rows"].as_array().unwrap().len(), &r["resultSets"][0]["truncated"]), (5, &json!(true)));
    });
}

#[test]
fn long_scripts_are_logged_up_to_a_limit() {
    with_db(async |t| {
        let r = t.post("/exec", json!({"statements": vec!["DO 1"; 250], "database": t.db})).await;
        let log = r.log();
        assert_eq!(log.iter().filter(|l| **l == "DO 1").count(), 200);
        assert_eq!(log.last(), Some(&"/* ... 50 more statements not logged */"));
        assert_eq!(r.expect()["executed"], 250);
    });
}

#[test]
fn a_long_query_blocks_the_session_and_can_be_cancelled() {
    with_db(async |t| {
        let sid = t.connect(&t.profile_id).await; // own session so other tests aren't blocked
        let post = async |path: &str, body| t.app.post(&format!("/s/{sid}{path}"), body).await;
        let started = Instant::now();
        let running = post("/exec", json!({"statements": ["SELECT SLEEP(20)"]}));
        let meanwhile = async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let busy = post("/exec", json!({"statements": ["SELECT 1"]})).await;
            assert!(busy.expect_error().contains("busy"));
            post("/cancel", json!({})).await.expect();
        };
        let (stopped, ()) = tokio::join!(running, meanwhile);
        assert_eq!(stopped.expect()["errors"][0]["code"], 1317);
        assert!(started.elapsed() < Duration::from_secs(15), "cancel took {:?}", started.elapsed());
        // The connection goes on working.
        assert_eq!(post("/exec", json!({"statements": ["SELECT 1"]})).await.expect()["resultSets"][0]["rows"], json!([["1"]]));
        post("/disconnect", json!({})).await.expect();
    });
}

#[test]
fn statement_statistics_show_scans_and_lookups() {
    with_db(async |t| {
        let statements =
            ["SELECT * FROM logs WHERE level = 1", "SELECT name FROM customers WHERE id = 1", "SELECT * FROM customers ORDER BY balance"];
        let r = t.post("/exec", json!({"statements": statements, "database": t.db, "stats": true})).await.expect();
        let stats = r["stats"].as_array().unwrap();
        assert_eq!(stats.iter().map(|s| s["statement"].as_i64().unwrap()).collect::<Vec<_>>(), [0, 1, 2]);
        let counter = |i: usize, name: &str| stats[i]["counters"][name].as_i64().unwrap_or(0);
        assert!(counter(0, "Handler_read_rnd_next") >= 3, "{}", stats[0]); // a full scan of the 3 rows
        assert!(counter(1, "Handler_read_key") >= 1, "{}", stats[1]); // a primary key lookup
        assert!(counter(1, "Handler_read_rnd_next") < 3, "{}", stats[1]); // reading the counters isn't counted
        assert!(counter(2, "Sort_rows") >= 3, "{}", stats[2]);
        assert_eq!(r["resultSets"].as_array().unwrap().len(), 3);
        assert_eq!(t.exec(&["SELECT 1"]).await["stats"], json!(null));
    });
}

async fn dump(t: &TestDb, query: &str) -> reqwest::Response {
    let url = format!("{}/api/s/{}/dump?db={}&token={TOKEN}{query}", t.app.base, t.sid, t.db);
    reqwest::get(url).await.unwrap()
}

#[test]
fn a_dump_contains_everything_and_tables_reimport_into_another_database() {
    with_db(async |t| {
        let res = dump(t, "").await;
        assert_eq!(res.headers()["content-type"], "application/sql; charset=utf-8");
        assert_eq!(res.headers()["content-disposition"], format!("attachment; filename=\"{}.sql\"", t.db));
        let full = res.text().await.unwrap();
        for part in ["CREATE TABLE `customers`", "INSERT INTO `customers`", "0xDEADBEEF", "Zoë", "DELIMITER ;;", "top_customers"] {
            assert!(full.contains(part), "{part}");
        }
        assert!(!full.contains(&format!("`{}`.", t.db))); // portable: no hard-coded schema names
        assert!(full.ends_with("SET CHARACTER_SET_CLIENT=@OLD_CHARACTER_SET_CLIENT */;\n"));

        let tables = dump(t, "&tables=%5B%22customers%22,%22orders%22,%22logs%22%5D").await.text().await.unwrap();
        assert!(!tables.contains("DELIMITER"));
        let copy = format!("{}_copy", t.db);
        t.cleanup_later(format!("DATABASE `{copy}`"));
        t.exec_root(&format!("CREATE DATABASE `{copy}`")).await;
        let mut c = t.server.connect(&t.server.user, &t.server.password, Some(&copy)).await.unwrap();
        c.query_drop(tables).await.unwrap();
        c.disconnect().await.unwrap();
        let customers = t.scalar("SELECT COUNT(*) FROM customers").await;
        assert_eq!(t.scalar(&format!("SELECT COUNT(*) FROM `{copy}`.customers")).await, customers);
        assert_eq!(t.scalar(&format!("SELECT HEX(avatar) FROM `{copy}`.customers WHERE id = 1")).await.unwrap(), "DEADBEEF");
        assert_eq!(t.scalar(&format!("SELECT name FROM `{copy}`.customers WHERE id = 3")).await.unwrap(), "Zoë Ünicode");
    });
}

#[test]
fn dump_errors_are_reported_before_or_in_the_file() {
    with_db(async |t| {
        assert_eq!(dump(t, "&tables=nope").await.status(), 500);
        let gone = reqwest::get(format!("{}/api/s/{}/dump?db=no_such_db&token={TOKEN}", t.app.base, t.sid)).await.unwrap();
        assert!(gone.text().await.unwrap().contains("-- ERROR: dump aborted: Unknown database"));
    });
}

#[test]
fn a_dump_ends_with_its_download() {
    with_db(async |t| {
        // Rows that take the server a minute to read and are too large to wait in buffers.
        t.exec_root("CREATE TABLE slow_base (n INT PRIMARY KEY)").await;
        t.exec_root("INSERT INTO slow_base VALUES (1), (2), (3), (4), (5), (6), (7), (8), (9), (10)").await;
        t.exec_root("CREATE TABLE big (id INT PRIMARY KEY, b LONGTEXT)").await;
        t.exec_root("INSERT INTO big SELECT a.n * 10 + b.n - 10, REPEAT('x', 1000000) FROM slow_base a, slow_base b").await;
        let reading = format!("SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE INFO LIKE 'SELECT `id`, `b` FROM `{}`.`big`%'", t.db);
        let mut res = dump(t, "&tables=%5B%22big%22%5D&structure=false").await;
        for _ in 0..5 {
            res.chunk().await.unwrap().unwrap();
        }
        assert_eq!(t.scalar(&reading).await.unwrap(), "1");
        drop(res);
        let started = Instant::now();
        while t.scalar(&reading).await.unwrap() != "0" {
            assert!(started.elapsed() < Duration::from_secs(5), "the query goes on");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        t.exec_root("DROP TABLE big, slow_base").await;
    });
}
