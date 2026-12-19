//! The server health report.

use crate::support::with_db;
use serde_json::{Value, json};

/// The entries of a list about one table of the test database; `name` is the property holding the table's name.
fn of_table<'a>(list: &'a Value, db: &str, table: &str, name: &str) -> Vec<&'a Value> {
    list.as_array().unwrap().iter().filter(|x| x["schema"] == db && x[name] == table).collect()
}

#[test]
fn collects_the_facts_the_checks_need() {
    with_db(async |t| {
        let s = t.suffix();
        let user = format!("zt_hc_{s}");
        // Problems the report should surface: no primary key, a non-InnoDB table, a redundant index, an auto-increment
        // column close to its maximum, a latin1 table and an account without a password.
        t.exec_root(&format!("CREATE TABLE hc_nopk_{s} (a INT, b INT, KEY ab (a, b), KEY a_only (a)) ENGINE=InnoDB")).await;
        t.exec_root(&format!("CREATE TABLE hc_myisam_{s} (id INT PRIMARY KEY) ENGINE=MyISAM")).await;
        t.exec_root(&format!("CREATE TABLE hc_ai_{s} (id TINYINT UNSIGNED AUTO_INCREMENT PRIMARY KEY, v INT) AUTO_INCREMENT=240")).await;
        t.exec_root(&format!("CREATE TABLE hc_latin_{s} (id INT PRIMARY KEY, name VARCHAR(20)) CHARACTER SET latin1")).await;
        t.cleanup_later(format!("USER '{user}'@'%'"));
        t.exec_root(&format!("CREATE USER '{user}'@'%'")).await;

        let res = t.get("/health").await;
        assert!(res.log().is_empty()); // read-only and not logged
        let r = res.expect();
        assert_eq!(r["server"], if t.is_mariadb { "mariadb" } else { "mysql" });
        assert!(r["variables"]["max_connections"].is_string() && r["status"]["Uptime"].is_string());
        let schemas = r["schemas"].as_array().unwrap();
        assert!(schemas.contains(&json!(t.db)) && !schemas.contains(&json!("mysql")));

        let tables = &r["tables"];
        let one = |list: Vec<&Value>| {
            assert_eq!(list.len(), 1);
            list[0].clone()
        };
        assert_eq!(one(of_table(tables, &t.db, &format!("hc_myisam_{s}"), "name"))["engine"], "MyISAM");
        let latin = one(of_table(tables, &t.db, &format!("hc_latin_{s}"), "name"));
        assert!(latin["collation"].as_str().unwrap().starts_with("latin1"));
        assert!(!tables.as_array().unwrap().iter().any(|x| x["schema"] == "mysql"));

        let mut nopk = of_table(&r["indexes"], &t.db, &format!("hc_nopk_{s}"), "table");
        nopk.sort_by_key(|x| x["name"].as_str());
        assert_eq!(nopk.iter().map(|x| &x["name"]).collect::<Vec<_>>(), ["a_only", "ab"]); // and no PRIMARY
        assert_eq!(nopk[1]["columns"], json!(["a", "b"]));

        let ai = one(of_table(&r["autoIncrement"], &t.db, &format!("hc_ai_{s}"), "table"));
        assert_eq!((&ai["type"], &ai["unsigned"]), (&json!("tinyint"), &json!(true)));
        assert!(ai["next"].as_u64().unwrap() >= 240);

        let accounts = r["accounts"].as_array().unwrap();
        let account = one(accounts.iter().filter(|a| a["user"] == user).collect());
        assert_eq!((&account["emptyPassword"], &account["allPrivileges"]), (&json!(true), &json!(false)));
        // The test account (root) is an administrator.
        assert!(accounts.iter().any(|a| !a["admin"].as_array().unwrap().is_empty()));

        assert!(r["replication"]["role"].is_string());
        let performance_schema = r["performanceSchema"].as_bool().unwrap();
        assert!(if performance_schema { r["unusedIndexes"].is_array() } else { r["unusedIndexes"].is_null() });
    });
}

#[test]
fn a_user_without_access_to_mysql_user_still_gets_a_report() {
    with_db(async |t| {
        let user = format!("zt_hc_lo_{}", t.suffix());
        t.cleanup_later(format!("USER '{user}'@'%'"));
        t.exec_root(&format!("CREATE USER '{user}'@'%' IDENTIFIED BY 'Secret_123'")).await;
        t.exec_root(&format!("GRANT SELECT ON `{}`.* TO '{user}'@'%'", t.db)).await;
        let sid = t.connect(&t.save_session(json!({"name": "health", "user": user, "password": "Secret_123"})).await).await;
        let r = t.app.get(&format!("/s/{sid}/health")).await.expect();
        assert!(r["accounts"].is_null());
        assert!(r["notes"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().contains("mysql.user")));
        // Only what the user can see: their database's tables.
        assert!(r["tables"].as_array().unwrap().iter().all(|x| x["schema"] == t.db));
    });
}
