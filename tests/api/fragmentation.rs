//! Host tab › Fragmentation.

use crate::support::with_db;

#[test]
fn lists_table_sizes_and_free_space_from_the_cache_or_fresh() {
    with_db(async |t| {
        let res = t.get("/fragmentation").await;
        assert!(res.log().is_empty()); // read-only and not logged
        let r = res.expect();
        assert_eq!(r["server"], if t.is_mariadb { "mariadb" } else { "mysql" });
        let tables = r["tables"].as_array().unwrap();
        let logs: Vec<_> = tables.iter().filter(|x| x["schema"] == t.db && x["name"] == "logs").collect();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0]["engine"], "InnoDB");
        assert!(logs[0]["dataBytes"].as_i64().unwrap() > 0 && logs[0]["freeBytes"].as_i64().unwrap() >= 0);
        let system = ["mysql", "sys", "information_schema", "performance_schema"];
        assert!(!tables.iter().any(|x| system.contains(&x["schema"].as_str().unwrap())));

        let fresh = t.get("/fragmentation?fresh=true").await;
        assert!(fresh.log().is_empty());
        assert_eq!(fresh.expect()["fresh"], true);

        // MySQL caches the statistics; forcing fresh ones must not leave the pooled connection with the cache off.
        if r["statsExpiry"].as_i64().is_some_and(|s| s > 0) {
            let again = t.get("/fragmentation").await.expect();
            assert_eq!(again["fresh"], false);
            assert_eq!(again["statsExpiry"], r["statsExpiry"]);
        }
    });
}
