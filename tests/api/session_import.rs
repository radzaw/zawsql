//! Importing sessions from other tools: read → pick → save.

use crate::support::{TestApp, block_on};
use aes::Aes128;
use base64::Engine;
use cbc::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
use serde_json::{Value, json};

fn file(name: &str, content: &[u8]) -> Value {
    json!({"name": name, "data": base64::engine::general_purpose::STANDARD.encode(content)})
}

/// credentials-config.json as DBeaver writes it: AES-128-CBC with its fixed key, the IV in front.
fn dbeaver_credentials() -> Vec<u8> {
    let key = 0xbabb4a9f774ab853c96c2d653dfe544a_u128.to_be_bytes();
    let iv = [7u8; 16];
    let json = include_bytes!("../../src/testdata/dbeaver-credentials.json");
    [iv.to_vec(), cbc::Encryptor::<Aes128>::new(&key.into(), &iv.into()).encrypt_padded_vec::<Pkcs7>(json)].concat()
}

#[test]
fn imported_sessions_are_saved_with_their_passwords_but_never_sent_to_the_page() {
    block_on(async {
        let app = TestApp::start().await;
        app.post("/sessions", json!({"name": "Local", "host": "127.0.0.1", "port": 3307, "user": "root"})).await.expect();

        let export = file("heidisql-settings.txt", include_bytes!("../../src/testdata/heidisql-settings.txt"));
        let read = app.post("/sessions/import/read", json!({"source": "heidisql", "files": [export]})).await.expect();
        assert!(!read.to_string().contains("secret")); // no password reaches the page
        let list = &read["sessions"];
        assert_eq!((&list[0]["exists"], &list[0]["hasPassword"]), (&json!("Local"), &json!(true))); // same server as the saved "Local"
        assert_eq!(list[1]["ssh"], "deploy@bastion.acme.com:2222");
        assert_eq!(list[2]["skip"], "PostgreSQL session");

        let pick = json!({"id": read["id"], "items": [
            {"index": 0, "name": "Local"},        // the name is taken: made unique
            {"index": 1, "name": ""},             // empty: the imported name
            {"index": 2, "name": "Reporting PG"}, // not a MySQL session: ignored
            {"index": 99, "name": "none"},
        ]});
        let saved = app.post("/sessions/import/save", pick).await.expect();
        let names: Vec<&str> = saved["saved"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Local (2)", "Customers / Acme prod"]);

        let sessions = app.get("/sessions").await.expect();
        let by_name = |name: &str| sessions.as_array().unwrap().iter().find(|s| s["name"] == name).unwrap().clone();
        let local = by_name("Local (2)");
        assert_eq!((&local["hasPassword"], &local["color"]), (&json!(true), &json!("#ff8000")));
        assert_eq!(app.app.store.get_password(local["id"].as_str().unwrap()).as_deref(), Some("secret"));
        assert_eq!(by_name("Customers / Acme prod")["sshEnabled"], true);

        // DBeaver: data-sources.json plus the encrypted credentials; a production connection gets the production color.
        let files = [
            file("data-sources.json", include_bytes!("../../src/testdata/dbeaver-data-sources.json")),
            file("credentials-config.json", &dbeaver_credentials()),
        ];
        let db = app.post("/sessions/import/read", json!({"source": "dbeaver", "files": files})).await.expect();
        let names: Vec<&str> = db["sessions"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Prod / Shop", "Maria local", "URL only", "PG"]);
        let saved = app.post("/sessions/import/save", json!({"id": db["id"], "items": [{"index": 0, "name": ""}]})).await.expect();
        let shop = &saved["saved"][0];
        assert_eq!((&shop["name"], &shop["production"]), (&json!("Prod / Shop"), &json!(true)));
        assert_eq!((&shop["color"], &shop["hasPassword"]), (&json!("#d13438"), &json!(true)));

        // Each read can be saved once.
        let again = app.post("/sessions/import/save", json!({"id": read["id"], "items": [{"index": 0, "name": "x"}]})).await;
        assert!(again.expect_error().contains("expired"));
        // Wrong file for the source: a clear message.
        let wrong = app.post("/sessions/import/read", json!({"source": "dbeaver", "files": [file("x.json", b"not json")]})).await;
        assert!(wrong.expect_error().contains("data-sources.json"));
        // Only locations found on this computer can be read, no arbitrary paths.
        let path = app.post("/sessions/import/read", json!({"source": "workbench", "location": "/etc/passwd"})).await;
        assert!(path.expect_error().contains("no longer available"));
        assert!(app.get("/sessions/import/sources").await.expect().is_array());
    });
}
