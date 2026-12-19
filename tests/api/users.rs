//! The user manager.

use crate::support::with_db;
use serde_json::{Value, json};

#[test]
fn read_only_sessions_can_view_accounts_but_not_change_them() {
    with_db(async |t| {
        let sid = t.connect(&t.save_session(json!({"name": "RO users", "readOnly": true})).await).await;
        assert!(!t.app.post(&format!("/s/{sid}/kill"), json!({"id": 1})).await.ok());
        assert!(!t.app.post(&format!("/s/{sid}/users/apply"), json!({"statements": ["DROP USER 'x'@'%'"]})).await.ok());
        assert!(t.app.get(&format!("/s/{sid}/users")).await.ok());
    });
}

#[test]
fn creates_parses_renames_and_drops_accounts() {
    with_db(async |t| {
        let (user, db) = (format!("zt_u{}", t.suffix()), &t.db);
        let renamed = format!("{user}b");
        t.cleanup_later(format!("USER '{user}'@'%'"));
        t.cleanup_later(format!("USER '{renamed}'@'%'"));
        let apply = async |statements: &[String], password: Option<&str>| {
            t.post("/users/apply", json!({"statements": statements, "password": password})).await
        };
        let load = async |user: &str| t.get(&format!("/user?user={user}&host=%25")).await.expect();

        let password = "Pw-123-secret!";
        let statements = [
            format!("CREATE USER '{user}'@'%' IDENTIFIED BY {{{{PASSWORD}}}}"),
            format!("GRANT SELECT, INSERT ON `{db}`.* TO '{user}'@'%'"),
            format!("GRANT SELECT (`id`), UPDATE (`name`) ON `{db}`.`customers` TO '{user}'@'%'"),
            format!("GRANT EXECUTE ON PROCEDURE `{db}`.`top_customers` TO '{user}'@'%'"),
            format!("GRANT SELECT ON `{db}`.`logs` TO '{user}'@'%' WITH GRANT OPTION"),
        ];
        assert!(apply(&statements, None).await.expect_error().contains("password is required"));
        let create = apply(&statements, Some(password)).await;
        assert!(!create.log().iter().any(|l| l.contains(password)));
        assert!(create.log().iter().any(|l| l.contains("'***'")));
        assert_eq!(create.expect(), json!({"executed": 5, "error": null}));
        t.server.connect(&user, password, Some(db)).await.unwrap().disconnect().await.unwrap();

        let users = t.get("/users").await.expect();
        assert!(users.as_array().unwrap().iter().any(|u| u["user"] == user));

        let d = load(&user).await;
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let privs = |g: &Value| g["privs"].as_array().unwrap().iter().map(text).collect::<Vec<_>>().join(",");
        let grants: Vec<_> = d["grants"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| format!("{}|{}|{}|{}|{}", text(&g["level"]), text(&g["table"]), text(&g["column"]), privs(g), g["grantOption"]))
            .collect();
        for expected in [
            "db|||SELECT,INSERT|false",
            "column|customers|id|SELECT|false",
            "column|customers|name|UPDATE|false",
            "routine|top_customers||EXECUTE|false",
            "table|logs||SELECT|true",
        ] {
            assert!(grants.iter().any(|g| g == expected), "{expected}: {grants:?}");
        }

        let statements = [format!("RENAME USER '{user}'@'%' TO '{renamed}'@'%'"), format!("REVOKE INSERT ON `{db}`.* FROM '{renamed}'@'%'")];
        apply(&statements, None).await.expect();
        let after = load(&renamed).await;
        assert!(after["grants"].as_array().unwrap().iter().any(|g| g["level"] == "db" && g["privs"] == json!(["SELECT"])));

        let statements = [format!("GRANT SELECT ON `{db}`.* TO '{renamed}'@'%'"), "GRANT NOPE ON *.* TO 'x'@'%'".into()];
        let failing = apply(&statements, None).await.expect();
        assert_eq!((&failing["executed"], &failing["error"]["statement"]), (&json!(1), &json!(1)));

        apply(&[format!("DROP USER '{renamed}'@'%'")], None).await.expect();
        assert_eq!(t.scalar(&format!("SELECT COUNT(*) FROM mysql.user WHERE User = '{renamed}'")).await.as_deref(), Some("0"));
    });
}

#[test]
fn a_password_quoted_by_a_syntax_error_is_masked() {
    with_db(async |t| {
        let r = t.post("/users/apply", json!({"statements": ["CREATE {{PASSWORD}} x"], "password": r"p'w\d"})).await;
        assert!(!r.0.to_string().contains("p'"), "{}", r.0);
        assert_eq!(r.log()[0], "CREATE '***' x");
        let error = &r.expect()["error"];
        assert_eq!(error["code"], 1064);
        assert!(error["message"].as_str().unwrap().contains("***"));
    });
}

#[test]
fn roles_are_listed_on_the_account() {
    with_db(async |t| {
        let (user, role) = (format!("zt_r{}", t.suffix()), format!("zt_role{}", t.suffix()));
        t.cleanup_later(format!("USER '{user}'@'%'"));
        t.cleanup_later(format!("ROLE {role}"));
        t.exec_root(&format!("CREATE ROLE {role}")).await;
        t.exec_root(&format!("CREATE USER '{user}'@'%'")).await;
        t.exec_root(&format!("GRANT {role} TO '{user}'@'%'")).await;
        let d = t.get(&format!("/user?user={user}&host=%25")).await.expect();
        let roles = d["roles"].as_array().unwrap();
        assert!(roles.len() == 1 && roles[0].as_str().unwrap().contains(&role), "{roles:?}");
    });
}
