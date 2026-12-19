//! Manual-commit query tabs: their own connection, changes visible elsewhere only after Commit.

use crate::support::{TOKEN, TestDb, with_db};
use serde_json::{Value, json};
use std::time::Duration;

async fn exec(t: &TestDb, tab: &str, statements: &[String]) -> Value {
    t.post("/exec", json!({"statements": statements, "database": t.db, "tab": tab})).await.expect()
}

/// As another connection sees it.
async fn count(t: &TestDb, table: &str) -> String {
    t.scalar(&format!("SELECT COUNT(*) FROM `{table}`")).await.unwrap()
}

fn has_note(r: &Value, text: &str) -> bool {
    r["notes"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().contains(text))
}

/// Creates a table and returns its name and that of a tab.
async fn create(t: &TestDb, prefix: &str) -> (String, String) {
    let table = format!("{prefix}_{}", &zawsql::util::new_id()[..6]);
    t.exec_root(&format!("CREATE TABLE `{table}` (id INT PRIMARY KEY, v INT) ENGINE=InnoDB")).await;
    let tab = format!("tab-{table}");
    (table, tab)
}

#[test]
fn changes_stay_in_the_tab_until_commit_or_rollback() {
    with_db(async |t| {
        let (table, tab) = create(t, "tx").await;
        let tx = async |path: &str| t.post(&format!("/tx/{tab}/{path}"), json!({"database": t.db})).await;
        let started = tx("start").await.expect();
        assert_eq!((&started["manual"], &started["open"], &started["since"]), (&json!(true), &json!(false), &json!(null)));

        let r = exec(t, &tab, &[format!("INSERT INTO `{table}` VALUES (1, 1), (2, 2)"), format!("SELECT COUNT(*) FROM `{table}`")]).await;
        assert_eq!(r["resultSets"][0]["rows"], json!([["2"]])); // the tab sees its own changes
        assert_eq!((&r["transaction"]["open"], &r["transaction"]["changes"]), (&json!(true), &json!(1)));
        assert_eq!(count(t, &table).await, "0"); // nobody else does
        // The other tabs (the session's own connection) don't see it either.
        assert_eq!(t.exec(&[&format!("SELECT COUNT(*) FROM `{table}`")]).await["resultSets"][0]["rows"], json!([["0"]]));

        let commit = tx("commit").await.expect();
        assert_eq!((&commit["done"], &commit["changes"], &commit["transaction"]["open"]), (&json!("commit"), &json!(1), &json!(false)));
        assert_eq!(count(t, &table).await, "2");

        exec(t, &tab, &[format!("DELETE FROM `{table}`")]).await;
        let rollback = tx("rollback").await;
        assert!(rollback.ok() && rollback.log().contains(&"ROLLBACK"));
        assert_eq!(count(t, &table).await, "2");

        // COMMIT typed in the editor ends the transaction too.
        let r = exec(t, &tab, &[format!("UPDATE `{table}` SET v = 10"), "COMMIT".into()]).await;
        assert_eq!(r["transaction"]["open"], false);
        assert!(has_note(&r, "COMMIT made the open transaction (1 change) permanent."));
        assert_eq!(t.scalar(&format!("SELECT COUNT(*) FROM `{table}` WHERE v = 10")).await.unwrap(), "2");

        // DDL commits implicitly: the user is told.
        let r = exec(t, &tab, &[format!("DELETE FROM `{table}` WHERE id = 1"), format!("CREATE TABLE `{table}_b` (a INT)")]).await;
        assert!(has_note(&r, "CREATE TABLE committed the open transaction (1 change)"));
        assert_eq!(count(t, &table).await, "1");
        t.exec_root(&format!("DROP TABLE `{table}_b`")).await;

        // SET autocommit is undone so the tab stays in manual mode.
        let r = exec(t, &tab, &["SET autocommit = 1".into(), format!("INSERT INTO `{table}` VALUES (5, 5)")]).await;
        assert!(has_note(&r, "keeps autocommit off"));
        assert_eq!(count(t, &table).await, "1");

        // Leaving manual mode needs a decision about what is open.
        assert!(tx("close").await.expect_error().contains("commit or roll it back first"));
        tx("close?then=rollback").await.expect();
        assert_eq!(count(t, &table).await, "1");
        assert_eq!(t.get(&format!("/tx/{tab}")).await.expect(), json!({"manual": false}));
        // A tab that still thinks it is in manual mode gets an error, never a silent auto-commit.
        let gone = t.post("/exec", json!({"statements": [format!("DELETE FROM `{table}`")], "database": t.db, "tab": tab})).await;
        assert!(gone.expect_error().contains("manual-commit connection is gone"));
        assert_eq!(count(t, &table).await, "1");
    });
}

#[test]
fn closing_the_window_rolls_back_its_tabs_and_frees_their_locks() {
    with_db(async |t| {
        let (table, tab) = create(t, "txw").await;
        t.exec_root(&format!("INSERT INTO `{table}` VALUES (1, 1)")).await;
        let heartbeat = async |what: &str| {
            let url = format!("{}/api/{what}?page=page-{table}", t.app.base);
            assert_eq!(t.app.http.post(url).header("X-Token", TOKEN).send().await.unwrap().status(), 200);
        };
        heartbeat("ping").await;
        t.post(&format!("/tx/{tab}/start"), json!({"database": t.db, "page": format!("page-{table}")})).await.expect();
        exec(t, &tab, &[format!("UPDATE `{table}` SET v = 2 WHERE id = 1")]).await; // holds the row lock

        heartbeat("bye").await;
        let manual = async || t.get(&format!("/tx/{tab}")).await.expect()["manual"] == true;
        for _ in 0..50 {
            if !manual().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!manual().await);
        // Rolled back, and the lock is gone: another connection changes the row at once (a held lock would wait 50 s).
        t.exec_root(&format!("UPDATE `{table}` SET v = 3 WHERE id = 1")).await;
        assert_eq!(t.scalar(&format!("SELECT v FROM `{table}`")).await.unwrap(), "3");
    });
}

#[test]
fn grid_edits_join_the_transaction_and_a_lost_connection_is_reported() {
    with_db(async |t| {
        let (table, tab) = create(t, "txg").await;
        t.exec_root(&format!("INSERT INTO `{table}` VALUES (1, 1)")).await;
        let v = async || t.scalar(&format!("SELECT v FROM `{table}`")).await.unwrap();
        let thread = t.post(&format!("/tx/{tab}/start"), json!({"database": t.db})).await.expect()["threadId"].clone();

        // An edit in the tab's result grid runs on its connection: no lock wait on its own transaction, and part of it.
        exec(t, &tab, &[format!("UPDATE `{table}` SET v = 2 WHERE id = 1")]).await;
        let op = json!({"op": "update", "original": {"id": "1", "v": "2"}, "values": {"v": "3"}});
        t.post("/rows", json!({"db": t.db, "table": table, "tab": tab, "ops": [op]})).await.expect();
        assert_eq!(t.get(&format!("/tx/{tab}")).await.expect()["changes"], 2);
        assert_eq!(v().await, "1");

        // The server drops the connection (wait_timeout, restart, KILL): its transaction is rolled back, and the next run
        // says so.
        t.exec_root(&format!("KILL {thread}")).await;
        let lost = t.post("/exec", json!({"statements": [format!("UPDATE `{table}` SET v = 9")], "database": t.db, "tab": tab})).await;
        assert!(lost.expect_error().contains("rolled back its open transaction (2 changes)"));
        assert_eq!(v().await, "1");
        // The tab has a fresh connection, still in manual mode.
        let again = exec(t, &tab, &[format!("UPDATE `{table}` SET v = 4")]).await;
        assert_eq!(again["transaction"]["changes"], 1);
        assert_eq!(v().await, "1");
        t.post(&format!("/tx/{tab}/close?then=commit"), json!({})).await.expect();
        assert_eq!(v().await, "4");
    });
}

#[test]
fn a_deadlock_is_reported_as_the_rollback_it_is() {
    with_db(async |t| {
        let (table, tab) = create(t, "txd").await;
        t.exec_root(&format!("INSERT INTO `{table}` VALUES (1, 1), (2, 2), (3, 3), (4, 4)")).await;
        let other = format!("{tab}-other");
        for tab in [&tab, &other] {
            t.post(&format!("/tx/{tab}/start"), json!({"database": t.db})).await.expect();
        }
        let set = |id: u32| format!("UPDATE `{table}` SET v = 9 WHERE id = {id}");
        exec(t, &tab, &[set(1)]).await;
        exec(t, &other, &[set(2), set(3), set(4)]).await;
        // Each waits for the other's row: the server rolls back one of them (the one with fewer changes).
        let statements = [set(1)];
        let waiting = exec(t, &other, &statements);
        let closing = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            exec(t, &tab, &[set(2)]).await
        };
        let (a, b) = tokio::join!(waiting, closing);
        let victim = if a["errors"] == json!([]) { &b } else { &a };
        assert_eq!(victim["errors"][0]["code"], 1213);
        assert_eq!(victim["transaction"]["open"], false);
        assert!(has_note(victim, "to resolve a deadlock"));
        for tab in [&tab, &other] {
            t.post(&format!("/tx/{tab}/close?then=rollback"), json!({})).await.expect();
        }
    });
}
