//! The binary log and relay log viewer.

use crate::replication::{replica, replica_session};
use crate::support::with_db;
use serde_json::Value;
use std::time::Duration;

fn infos_contain(events: &Value, text: &str) -> bool {
    events.as_array().unwrap().iter().any(|e| e["info"].as_str().is_some_and(|i| i.contains(text)))
}

#[test]
fn files_and_pages_of_events_of_the_binary_log() {
    with_db(async |t| {
        let f = t.get("/binlog/files").await.expect();
        if f["logBin"] == false {
            assert!(f["reason"].as_str().unwrap().contains("log_bin"));
            return;
        }
        t.exec_root("CREATE TABLE bl_probe (id INT PRIMARY KEY)").await;
        t.exec_root("INSERT INTO bl_probe VALUES (1), (2), (3)").await;
        let f = t.get("/binlog/files").await.expect();
        let file = f["files"].as_array().unwrap().last().unwrap()["name"].as_str().unwrap();
        assert_eq!(f["current"]["file"], file);

        let page = async |query: String| t.get(&format!("/binlog/events?file={file}&{query}")).await;
        let r = page("log=binary&limit=5000".into()).await;
        assert!(r.log().is_empty()); // browsing is not logged
        let all = r.expect()["events"].take();
        assert_eq!(all[0]["type"], "Format_desc");
        assert!(infos_contain(&all, "CREATE TABLE bl_probe"));

        // Pages follow on from each other without gaps or overlaps.
        let p1 = page("limit=2".into()).await.expect();
        assert_eq!(p1["events"].as_array().unwrap().len(), 2);
        assert_eq!(p1["next"], all[2]["pos"]);
        let p2 = page(format!("from={}&limit=2", p1["next"])).await.expect();
        assert_eq!(p2["events"][0]["pos"], p1["next"]);

        // The end of the file: no next page.
        let last = &all.as_array().unwrap().last().unwrap()["pos"];
        assert!(page(format!("from={last}&limit=10")).await.expect()["next"].is_null());

        assert!(t.get("/binlog/events?log=nope").await.expect_error().contains("nope"));
    });
}

#[test]
fn the_relay_log_of_a_replica_channel() {
    with_db(async |t| {
        if replica(t).is_none() {
            return;
        }
        let sid = replica_session(t, false).await;
        t.exec_root("CREATE TABLE bl_relay (id INT PRIMARY KEY)").await;
        for _ in 0..50 {
            let relay = t.app.get(&format!("/s/{sid}/binlog/files")).await.expect()["relay"][0].take();
            let (channel, file) = (relay["channel"].as_str().unwrap(), relay["file"].as_str().unwrap());
            let path = format!("/s/{sid}/binlog/events?log=relay&channel={channel}&file={file}&limit=5000");
            if infos_contain(&t.app.get(&path).await.expect()["events"], "bl_relay") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the CREATE TABLE never showed up in the relay log");
    });
}
