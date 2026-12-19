//! Browsing databases, objects, table metadata and data.

use crate::support::{TestDb, with_db};
use serde_json::{Value, json};

/// The list's values of one field.
fn field<'a>(list: &'a Value, name: &str) -> Vec<&'a str> {
    list.as_array().unwrap().iter().map(|x| x[name].as_str().unwrap()).collect()
}

fn by_name<'a>(list: &'a Value, name: &str) -> &'a Value {
    list.as_array().unwrap().iter().find(|x| x["name"] == name).unwrap_or_else(|| panic!("no {name} in {list}"))
}

fn len(list: &Value) -> usize {
    list.as_array().unwrap().len()
}

/// GET on the shared session with `db` and the given query parameters.
async fn get(t: &TestDb, path: &str, query: &[(&str, &str)]) -> crate::support::Reply {
    let url = reqwest::Url::parse_with_params("http://x/", [("db", t.db.as_str())].iter().chain(query)).unwrap();
    t.get(&format!("/{path}?{}", url.query().unwrap())).await
}

#[test]
fn lists_all_object_types() {
    with_db(async |t| {
        let objects = get(t, "objects", &[]).await.expect();
        let objects: Vec<String> =
            objects.as_array().unwrap().iter().map(|o| format!("{}:{}", o["type"].as_str().unwrap(), o["name"].as_str().unwrap())).collect();
        for o in ["table:customers", "view:v_orders", "procedure:top_customers", "function:sneaky", "trigger:trg_orders_bi"] {
            assert!(objects.iter().any(|x| x == o), "{o} in {objects:?}");
        }
    });
}

#[test]
fn routines_come_with_their_parameters_for_editor_hints() {
    with_db(async |t| {
        let list = get(t, "routines", &[]).await.expect();
        let procedure = by_name(&list, "top_customers");
        assert_eq!((&procedure["type"], &procedure["returns"], len(&procedure["params"])), (&json!("procedure"), &json!(null), 1));
        let p = &procedure["params"][0];
        assert_eq!((&p["mode"], &p["name"]), (&json!("IN"), &json!("n")));
        assert!(["int", "int(11)"].contains(&p["type"].as_str().unwrap().to_lowercase().as_str())); // MariaDB: int(11)

        // A function without parameters: only its return type, no parameter row.
        let function = by_name(&list, "sneaky");
        assert_eq!(function["type"], "function");
        assert!(function["returns"].as_str().unwrap().to_lowercase().starts_with("int"));
        assert_eq!(function["params"], json!([]));
    });
}

#[test]
fn table_metadata_includes_columns_indexes_foreign_keys_and_create_code() {
    with_db(async |t| {
        let c = get(t, "table", &[("table", "customers")]).await.expect();
        assert_eq!(len(&c["columns"]), 10);
        for (name, kind) in [("PRIMARY", "PRIMARY"), ("uq_email", "UNIQUE"), ("idx_name", "KEY")] {
            assert_eq!(by_name(&c["indexes"], name)["type"], kind);
        }
        assert!(c["create"].as_str().unwrap().contains("CREATE TABLE"));
        assert_eq!(c["options"]["comment"], "Customer list");
        assert!(c["options"]["autoIncrement"].as_str().unwrap().parse::<u32>().unwrap() >= 4);

        let o = get(t, "table", &[("table", "orders")]).await.expect();
        assert_eq!(len(&o["foreignKeys"]), 1);
        assert_eq!((&o["foreignKeys"][0]["refTable"], &o["foreignKeys"][0]["onDelete"]), (&json!("customers"), &json!("CASCADE")));
    });
}

#[test]
fn relations_list_a_tables_foreign_keys_and_those_pointing_at_it() {
    with_db(async |t| {
        let res = get(t, "relations", &[("table", "orders")]).await;
        assert!(res.log().is_empty()); // asked on every Data tab open: not logged
        let o = res.expect();
        assert_eq!((len(&o["outgoing"]), &o["incoming"]), (1, &json!([])));
        let fk = &o["outgoing"][0];
        assert_eq!((&fk["refTable"], &fk["refDb"]), (&json!("customers"), &json!(t.db)));
        assert_eq!((&fk["columns"], &fk["refColumns"]), (&json!(["customer_id"]), &json!(["id"])));

        let c = get(t, "relations", &[("table", "customers")]).await.expect();
        assert_eq!((&c["outgoing"], len(&c["incoming"])), (&json!([]), 1));
        let fk = &c["incoming"][0];
        assert_eq!((&fk["table"], &fk["db"]), (&json!("orders"), &json!(t.db)));
        assert_eq!((&fk["columns"], &fk["refColumns"]), (&json!(["customer_id"]), &json!(["id"])));
    });
}

#[test]
fn test_data_info_has_columns_keys_and_parent_samples() {
    with_db(async |t| {
        let res = get(t, "datagen", &[("table", "orders")]).await;
        assert!(res.log().is_empty());
        let o = res.expect();
        by_name(&o["columns"], "customer_id");
        assert_eq!(o["columns"][0]["isAutoIncrement"], true);
        assert_eq!(len(&o["samples"]), 1);
        let sample = &o["samples"][0];
        assert_eq!((&sample["name"], &sample["kinds"]), (&json!("fk_orders_customer"), &json!(["int"])));
        assert!(len(&sample["rows"]) >= 2);
        assert_eq!(o["maxima"], json!({})); // orders.id is AUTO_INCREMENT: no maximum needed

        // sales has a composite primary key with a non-AUTO_INCREMENT integer: its current maximum comes along.
        let s = get(t, "datagen", &[("table", "sales")]).await.expect();
        assert_eq!(s["maxima"], json!({"id": "2"}));
        assert!(get(t, "datagen", &[("table", "v_orders")]).await.expect_error().contains("not views"));
    });
}

#[test]
fn columns_are_listed_with_their_types() {
    with_db(async |t| {
        let list = get(t, "columns", &[("table", "logs")]).await.expect();
        assert_eq!(field(&list, "name"), ["msg", "level", "at"]);
        assert_eq!(list[0]["type"], "varchar(200)");
    });
}

#[test]
fn data_values_are_formatted_for_display() {
    with_db(async |t| {
        let d = get(t, "data", &[("table", "customers"), ("limit", "1000"), ("order", "id")]).await.expect();
        let alice = &d["rows"][0];
        for (i, v) in [(3, "120.50"), (5, "0xDEADBEEF"), (6, "1"), (8, "1990-05-01"), (9, "line1\nline2")] {
            assert_eq!(alice[i], v);
        }
        let created = regex::Regex::new(r"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d").unwrap();
        assert!(created.is_match(alice[7].as_str().unwrap()));
        assert_eq!((&d["rows"][1][2], &d["rows"][2][1]), (&json!(null), &json!("Zoë Ünicode")));
        assert_eq!(d["keySource"], "primary");

        let orders = get(t, "data", &[("table", "orders"), ("order", "total"), ("dir", "desc")]).await.expect();
        assert_eq!(orders["rows"][0][2], "1E+20");
        assert!(orders["rows"].as_array().unwrap().iter().any(|r| r[3] == "-01:00:00"));
    });
}

#[test]
fn where_filter_paging_and_tables_without_key() {
    with_db(async |t| {
        let f = get(t, "data", &[("table", "customers"), ("where", "name LIKE 'Z%'")]).await.expect();
        assert_eq!(len(&f["rows"]), 1);

        // Page within the three seeded rows only; other tests may add customers to the shared schema.
        let page = [("table", "customers"), ("limit", "2"), ("offset", "2"), ("order", "id"), ("where", "id <= 3")];
        let page = get(t, "data", &page).await.expect();
        assert_eq!((len(&page["rows"]), &page["rows"][0][0]), (1, &json!("3")));

        assert_eq!(get(t, "data", &[("table", "logs")]).await.expect()["keySource"], "none");
        assert_eq!(get(t, "data", &[("table", "v_orders")]).await.expect()["isView"], true);
    });
}

#[test]
fn hidden_columns_are_left_out_of_the_select() {
    with_db(async |t| {
        // The key stays (edits find rows by it); every table column is still described, `fetched` says which the rows hold.
        let hide = json!(["id", "AVATAR", "notes", "nope"]).to_string();
        let d = get(t, "data", &[("table", "customers"), ("order", "id"), ("limit", "1"), ("hide", &hide)]).await.expect();
        assert_eq!(d["fetched"], json!(["id", "name", "email", "balance", "status", "is_vip", "created_at", "birthday"]));
        assert_eq!(len(&d["rows"][0]), 8);
        assert_eq!(by_name(&d["columns"], "avatar")["kind"], "binary");
        assert_eq!(d["rows"][0][1], "Alice");

        // Without a unique key every column is read (edits match on all of them); nothing hidden: SELECT * as before.
        let logs = get(t, "data", &[("table", "logs"), ("hide", "[\"msg\"]")]).await.expect();
        assert_eq!((&logs["fetched"], len(&logs["rows"][0])), (&json!(null), 3));
        let all = get(t, "data", &[("table", "customers"), ("limit", "1")]).await.expect();
        assert_eq!(all["fetched"], json!(null));

        assert!(!get(t, "data", &[("table", "customers"), ("hide", "notjson")]).await.ok());
    });
}

#[test]
fn partitions_are_reported() {
    with_db(async |t| {
        let p = get(t, "table", &[("table", "sales")]).await.expect()["partitions"].clone();
        assert_eq!(p["method"], "RANGE");
        assert_eq!(field(&p["partitions"], "name"), ["p2023", "pmax"]);
        assert_eq!((&p["partitions"][1]["description"], &p["partitions"][0]["comment"]), (&json!("MAXVALUE"), &json!("old")));
        assert_eq!(get(t, "table", &[("table", "customers")]).await.expect()["partitions"], json!(null));
    });
}

#[test]
fn subpartitions_are_reported_with_names_and_comments() {
    with_db(async |t| {
        let auto = format!("sub_auto_{}", t.suffix());
        let named = format!("sub_named_{}", t.suffix());
        t.exec_root(&format!(
            "CREATE TABLE `{auto}` (id INT NOT NULL, y INT NOT NULL, PRIMARY KEY (id, y))
             PARTITION BY RANGE (y) SUBPARTITION BY HASH (id) SUBPARTITIONS 2 (
               PARTITION p0 VALUES LESS THAN (2000) COMMENT 'old', PARTITION p1 VALUES LESS THAN MAXVALUE)"
        ))
        .await;
        t.exec_root(&format!(
            "CREATE TABLE `{named}` (id INT NOT NULL, y INT NOT NULL, PRIMARY KEY (id, y))
             PARTITION BY LIST (y) SUBPARTITION BY KEY (id) (
               PARTITION p0 VALUES IN (1, 2) COMMENT 'pc' (SUBPARTITION s0 COMMENT 'sc0', SUBPARTITION s1),
               PARTITION p1 VALUES IN (3) (SUBPARTITION s2, SUBPARTITION s3))"
        ))
        .await;

        let a = get(t, "table", &[("table", &auto)]).await.expect()["partitions"].clone();
        assert_eq!((&a["subMethod"], &a["subExpression"]), (&json!("HASH"), &json!("`id`")));
        // The server names them <partition>sp<n>; a subpartition without a comment shows the partition's.
        assert_eq!(a["partitions"][0]["subNames"], json!(["p0sp0", "p0sp1"]));
        assert_eq!(a["partitions"][0]["subComments"], json!(["old", "old"]));
        assert_eq!(a["partitions"][1]["subpartitions"], 2);

        let n = get(t, "table", &[("table", &named)]).await.expect()["partitions"].clone();
        assert_eq!(n["subMethod"], "KEY");
        assert_eq!(n["partitions"][0]["subNames"], json!(["s0", "s1"]));
        assert_eq!(n["partitions"][0]["subComments"], json!(["sc0", "pc"]));
        assert_eq!(n["partitions"][1]["subNames"], json!(["s2", "s3"]));
        // Plain partitions have no subpartitions.
        let plain = get(t, "table", &[("table", "sales")]).await.expect();
        assert_eq!(plain["partitions"]["partitions"][0]["subNames"], json!([]));
    });
}

#[test]
fn shows_create_code() {
    with_db(async |t| {
        let code = get(t, "create", &[("type", "procedure"), ("name", "top_customers")]).await.expect();
        assert!(code["code"].as_str().unwrap().contains("top_customers"));
        assert!(get(t, "create", &[("type", "x; DROP"), ("name", "y")]).await.expect_error().contains("Invalid object type"));
    });
}
