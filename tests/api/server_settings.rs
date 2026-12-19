//! Host tab › Events and Variables.

use crate::support::with_db;
use serde_json::{Value, json};

fn event<'a>(list: &'a Value, name: &str) -> &'a Value {
    list["events"].as_array().unwrap().iter().find(|e| e["name"] == name).unwrap()
}

#[test]
fn events_are_listed_enabled_disabled_and_dropped() {
    with_db(async |t| {
        t.exec_root("CREATE EVENT ev_hourly ON SCHEDULE EVERY 1 HOUR STARTS '2030-01-01 00:00:00' DO DELETE FROM logs WHERE level > 99").await;
        t.exec_root("CREATE EVENT ev_once ON SCHEDULE AT '2030-06-01 12:00:00' ON COMPLETION PRESERVE DISABLE COMMENT 'later' DO SELECT 1").await;

        let list = t.get("/events").await.expect();
        assert!(["ON", "OFF", "DISABLED"].contains(&list["scheduler"].as_str().unwrap()));
        let hourly = event(&list, "ev_hourly");
        for (key, value) in [("db", t.db.as_str()), ("type", "RECURRING"), ("intervalField", "HOUR"), ("intervalValue", "1")] {
            assert_eq!(hourly[key], value, "{key}");
        }
        assert!(hourly["starts"].as_str().unwrap().starts_with("2030-01-01 00:00:00"));
        assert!(hourly["nowThere"].is_string());
        let once = event(&list, "ev_once");
        for (key, value) in [("type", "ONE TIME"), ("status", "DISABLED"), ("onCompletion", "PRESERVE"), ("comment", "later")] {
            assert_eq!(once[key], value, "{key}");
        }

        let act = async |name: &str, action: &str| t.post("/events/action", json!({"db": t.db, "name": name, "action": action})).await.expect();
        act("ev_once", "enable").await;
        act("ev_hourly", "disable").await;
        let list = t.get("/events").await.expect();
        assert_eq!((&event(&list, "ev_once")["status"], &event(&list, "ev_hourly")["status"]), (&json!("ENABLED"), &json!("DISABLED")));

        act("ev_once", "drop").await;
        act("ev_hourly", "drop").await;
        let left = format!(r"SELECT COUNT(*) FROM information_schema.EVENTS WHERE EVENT_SCHEMA = '{}' AND EVENT_NAME LIKE 'ev\_%'", t.db);
        assert_eq!(t.scalar(&left).await.as_deref(), Some("0"));
    });
}

#[test]
fn event_scheduler_can_be_switched_and_is_restored() {
    with_db(async |t| {
        let before = t.scalar("SELECT @@global.event_scheduler").await.unwrap().to_uppercase();
        if before == "DISABLED" {
            return; // can't be switched on such a server
        }
        let switched = t.post("/events/scheduler", json!({"on": before != "ON"})).await;
        let list = t.get("/events").await;
        t.exec_root(&format!("SET GLOBAL event_scheduler = {before}")).await;
        switched.expect();
        assert_eq!(list.expect()["scheduler"], if before == "ON" { "OFF" } else { "ON" });
    });
}

#[test]
fn variables_show_where_they_come_from_and_can_be_changed() {
    with_db(async |t| {
        let before = t.scalar("SELECT @@global.net_read_timeout").await.unwrap();
        let set = async |value: Option<&str>| {
            t.post("/variables/set", json!({"name": "net_read_timeout", "scope": "global", "value": value, "default": value.is_none()})).await
        };
        let set_47 = set(Some("47")).await;
        let changed = t.scalar("SELECT @@global.net_read_timeout").await;
        let list = t.get("/host?kind=variables").await;
        let set_default = set(None).await;
        let default = t.scalar("SELECT @@global.net_read_timeout").await;
        t.exec_root(&format!("SET GLOBAL net_read_timeout = {before}")).await;

        set_47.expect();
        assert_eq!(changed.as_deref(), Some("47"));
        let rs = list.expect();
        let names: Vec<_> = rs["columns"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Variable", "Session", "Global", "Set by", "Default", "Range", "Note"]);
        let row = rs["rows"].as_array().unwrap().iter().find(|r| r[0] == "net_read_timeout").unwrap();
        assert_eq!((&row[2], &row[3]), (&json!("47"), &json!("SET GLOBAL")));
        set_default.expect();
        assert_eq!(default.as_deref(), Some("30"));
    });
}

#[test]
fn read_only_sessions_cannot_change_settings() {
    with_db(async |t| {
        let sid = t.connect(&t.save_session(json!({"name": "RO settings", "readOnly": true})).await).await;
        assert!(t.app.get(&format!("/s/{sid}/events")).await.ok());
        for (path, body) in [
            ("events/scheduler", json!({"on": true})),
            ("events/action", json!({"db": t.db, "name": "x", "action": "drop"})),
            ("variables/set", json!({"name": "net_read_timeout", "scope": "global", "value": "40", "default": false})),
        ] {
            assert!(t.app.post(&format!("/s/{sid}/{path}"), body).await.expect_error().contains("read-only"), "{path}");
        }
    });
}
