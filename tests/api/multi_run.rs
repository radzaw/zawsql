//! Running statements on several saved sessions at once.

use crate::support::with_db;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn server<'a>(data: &'a Value, id: &str) -> &'a Value {
    data["servers"].as_array().unwrap().iter().find(|s| s["session"] == id).unwrap()
}

#[test]
fn runs_on_connected_and_saved_sessions_and_logs_each_server() {
    with_db(async |t| {
        let other = t.save_session(json!({"name": "MR other"})).await;
        let statements = ["SELECT DATABASE() AS db", "SELECT COUNT(*) AS n FROM customers"];
        let body = json!({"runId": "mr1", "sessions": [t.profile_id, other, other], "statements": statements, "database": t.db});
        let r = t.app.post("/multi/run", body).await;
        let d = r.clone().expect();
        assert_eq!(d["servers"].as_array().unwrap().len(), 2);
        let customers = t.scalar("SELECT COUNT(*) FROM customers").await;
        for id in [&t.profile_id, &other] {
            let s = server(&d, id);
            assert_eq!((&s["ok"], &s["executed"]), (&json!(true), &json!(2)), "{s}");
            assert_eq!(s["resultSets"][0]["rows"], json!([[t.db]]));
            assert_eq!(s["resultSets"][1]["rows"], json!([[customers]]));
        }
        // Each server's lines under a header, with the times they were logged.
        let log = r.log();
        assert!(log.iter().any(|l| l.starts_with("/* On \"Test server\": 2 of 2 statements")));
        let header = log.iter().position(|l| l.starts_with("/* On \"MR other\": 2 of 2 statements")).unwrap();
        // Connected for the run.
        assert!(log[header + 1..].iter().take_while(|l| !l.starts_with("/* On ")).any(|l| l.starts_with("/* Connecting to")));
        assert!(t.app.app.connections.find_by_profile(&other).is_none()); // and disconnected after it
    });
}

#[test]
fn changes_run_on_every_server_and_failures_stay_per_server() {
    with_db(async |t| {
        t.exec_root("CREATE TABLE mr_hits (who VARCHAR(20))").await;
        let second = t.save_session(json!({"name": "MR second"})).await;
        let bad = t.save_session(json!({"name": "MR bad password", "password": "definitely-wrong"})).await;
        let read_only = t.save_session(json!({"name": "MR read-only", "readOnly": true})).await;
        let body = json!({
            "runId": "mr2", "sessions": [t.profile_id, second, bad, read_only, "gone"], "database": t.db, "stopOnError": false,
            "statements": ["INSERT INTO mr_hits VALUES (CONNECTION_ID())", "SELECT * FROM no_such_table", "SELECT 1 AS one"],
        });
        let d = t.app.post("/multi/run", body).await.expect();

        // Once per writable server, on its own connection.
        assert_eq!(t.scalar("SELECT COUNT(DISTINCT who) FROM mr_hits").await.unwrap(), "2");
        let s = server(&d, &second);
        assert_eq!((&s["ok"], &s["affected"]), (&json!(false), &json!(1)));
        assert_eq!((&s["executed"], &s["errors"][0]["code"]), (&json!(2), &json!(1146))); // went on after the error

        let denied = server(&d, &bad);
        assert!(denied["error"].as_str().unwrap().contains("Access denied"));
        assert_eq!(denied["executed"], 0);

        let blocked = server(&d, &read_only);
        assert_eq!((&blocked["readOnly"], &blocked["errors"][0]["code"]), (&json!(true), &json!(0)));
        assert_eq!(blocked["resultSets"].as_array().unwrap().len(), 1); // SELECT 1 still ran
        assert_eq!(server(&d, "gone")["error"], "The saved session no longer exists.");
        for id in [&second, &bad, &read_only] {
            assert!(t.app.app.connections.find_by_profile(id).is_none());
        }
    });
}

#[test]
fn stops_at_the_first_error_and_needs_a_saved_password() {
    with_db(async |t| {
        let no_password = t.save_session(json!({"name": "MR no password", "password": null, "savePassword": false})).await;
        let statements = ["SELECT * FROM no_such_table", "SELECT 2"];
        let body = json!({"runId": "mr3", "sessions": [t.profile_id, no_password], "statements": statements, "database": t.db});
        let d = t.app.post("/multi/run", body).await.expect();
        let s = server(&d, &t.profile_id);
        assert_eq!((&s["executed"], &s["resultSets"]), (&json!(0), &json!([])));
        assert!(server(&d, &no_password)["error"].as_str().unwrap().contains("password isn't saved"));
    });
}

#[test]
fn a_run_can_be_stopped() {
    with_db(async |t| {
        let other = t.save_session(json!({"name": "MR stopped"})).await;
        let started = Instant::now();
        let body = json!({"runId": "mr4", "sessions": [t.profile_id, other], "statements": ["SELECT SLEEP(20)", "SELECT 1"]});
        let running = t.app.post("/multi/run", body);
        let cancel = async || t.app.post("/multi/cancel", json!({"runId": "mr4"})).await.expect();
        let stop = async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert_eq!(cancel().await, json!({"cancelled": true}));
        };
        let (r, ()) = tokio::join!(running, stop);
        let d = r.expect();
        assert!(started.elapsed() < Duration::from_secs(15), "stop took {:?}", started.elapsed());
        assert_eq!(d["cancelled"], true);
        for id in [&t.profile_id, &other] {
            assert_eq!(server(&d, id)["error"], "Stopped.");
        }
        assert!(t.app.app.connections.find_by_profile(&other).is_none());
        assert_eq!(cancel().await, json!({"cancelled": false}));
    });
}
