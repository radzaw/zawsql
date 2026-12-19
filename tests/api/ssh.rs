//! Connecting through an SSH server: ZAWSQL_TEST_SSH_HOST (enables these tests, see tests/ssh), ZAWSQL_TEST_SSH_PORT,
//! ZAWSQL_TEST_SSH_USER, ZAWSQL_TEST_SSH_PASSWORD, and the database as seen from the SSH server:
//! ZAWSQL_TEST_SSH_DB_HOST, ZAWSQL_TEST_SSH_DB_PORT.

use crate::support::{TestDb, env, repo_file, with_db};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const HOST_KEY_UNKNOWN: i64 = zawsql::api::SSH_HOST_KEY_UNKNOWN as i64;

fn with_ssh<F: AsyncFnOnce(&TestDb)>(test: F) {
    if env("ZAWSQL_TEST_SSH_HOST").is_some() {
        with_db(test);
    }
}

fn ssh_host() -> String {
    env("ZAWSQL_TEST_SSH_HOST").unwrap()
}
fn ssh_port() -> u16 {
    env("ZAWSQL_TEST_SSH_PORT").map_or(22, |p| p.parse().unwrap())
}
fn ssh_user() -> String {
    env("ZAWSQL_TEST_SSH_USER").unwrap_or("tunnel".into())
}
fn ssh_password() -> String {
    env("ZAWSQL_TEST_SSH_PASSWORD").unwrap_or("tunnel-pass".into())
}

/// A profile that logs in to the SSH server by password; `extra` overrides or adds fields.
fn profile(t: &TestDb, name: &str, extra: Value) -> Value {
    let mut p = json!({
        "name": format!("{name} {}", t.suffix()), "host": env("ZAWSQL_TEST_SSH_DB_HOST").unwrap_or("127.0.0.1".into()),
        "port": env("ZAWSQL_TEST_SSH_DB_PORT").map_or(3306, |p| p.parse().unwrap()),
        "user": t.server.user, "password": t.server.password, "savePassword": true,
        "sshEnabled": true, "sshHost": ssh_host(), "sshPort": ssh_port(), "sshUser": ssh_user(),
        "sshAuth": "password", "sshSecret": ssh_password(),
    });
    p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    p
}

async fn save(t: &TestDb, name: &str, extra: Value) -> String {
    t.app.post("/sessions", profile(t, name, extra)).await.expect()["id"].as_str().unwrap().to_string()
}

/// Connects, trusting the host key the server presents (what the user does after checking the fingerprint).
async fn connect_trusting(t: &TestDb, id: &str) -> String {
    let first = t.app.post("/connect", json!({"sessionId": id})).await;
    assert_eq!(first.code(), Some(HOST_KEY_UNKNOWN), "{first:?}");
    trust(t, id, &first.0["data"]["fingerprint"]).await;
    t.connect(id).await
}

async fn trust(t: &TestDb, id: &str, fingerprint: &Value) {
    t.app.post(&format!("/sessions/{id}/hostkey"), json!({"fingerprint": fingerprint})).await.expect();
}

#[test]
fn unknown_host_key_must_be_confirmed_then_queries_run_through_the_tunnel() {
    with_ssh(async |t| {
        let id = save(t, "SSH pw", json!({})).await;
        let first = t.app.post("/connect", json!({"sessionId": id})).await;
        assert!(!first.ok());
        assert_eq!(first.code(), Some(HOST_KEY_UNKNOWN));
        let fingerprint = &first.0["data"]["fingerprint"];
        assert!(fingerprint.as_str().unwrap().starts_with("SHA256:"));
        assert!(!first.log().iter().any(|l| l.contains(&ssh_password())));

        trust(t, &id, fingerprint).await;
        let info = t.app.post("/connect", json!({"sessionId": id})).await.expect();
        let sid = info["sid"].as_str().unwrap();
        assert_eq!(info["ssh"], format!("{}@{}", ssh_user(), ssh_host()));

        let dbs = t.app.get(&format!("/s/{sid}/databases")).await.expect();
        assert!(dbs.as_array().unwrap().contains(&json!(t.db)));
        let rows = json!({"statements": ["SELECT COUNT(*) FROM customers WHERE id <= 3"], "database": t.db});
        let rows = t.app.post(&format!("/s/{sid}/exec"), rows).await.expect();
        assert_eq!(rows["resultSets"][0]["rows"][0][0], "3");
        // Metadata connections (pooled, separate) use the tunnel too.
        t.app.get(&format!("/s/{sid}/data?db={}&table=customers", t.db)).await.expect();
        t.app.post(&format!("/s/{sid}/disconnect"), json!({})).await.expect();
    });
}

#[test]
fn private_keys_from_file_or_pasted_text_with_and_without_passphrase() {
    with_ssh(async |t| {
        let file = |name: &str| repo_file("tests/ssh").join(name).to_str().unwrap().to_string();
        let ed = file("test_ed25519");
        let pasted = std::fs::read_to_string(&ed).unwrap();
        let rsa = file("test_rsa");
        for (name, extra) in [
            ("SSH key", json!({"sshAuth": "key", "sshKeyFile": ed, "sshSecret": null})),
            ("SSH pasted", json!({"sshAuth": "key", "sshKeyFile": pasted, "sshSecret": null})),
            ("SSH rsa", json!({"sshAuth": "key", "sshKeyFile": rsa, "sshSecret": "key-passphrase"})),
        ] {
            let sid = connect_trusting(t, &save(t, name, extra).await).await;
            t.app.get(&format!("/s/{sid}/databases")).await.expect();
            t.app.post(&format!("/s/{sid}/disconnect"), json!({})).await.expect();
        }

        let error = async |name: &str, extra: Value| {
            let id = save(t, name, extra).await;
            t.app.post("/connect", json!({"sessionId": id})).await.expect_error()
        };
        let no_pass = error("SSH rsa nopass", json!({"sshAuth": "key", "sshKeyFile": rsa, "sshSecret": null})).await;
        assert!(no_pass.contains("passphrase"), "{no_pass}");
        let missing = error("SSH missing", json!({"sshAuth": "key", "sshKeyFile": "/nope/id_ed25519", "sshSecret": null})).await;
        assert!(missing.contains("not found"), "{missing}");
    });
}

#[test]
fn changed_host_key_and_wrong_password_are_refused() {
    with_ssh(async |t| {
        let id = save(t, "SSH mitm", json!({"sshHostKey": "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"})).await;
        let changed = t.app.post("/connect", json!({"sessionId": id})).await;
        assert_ne!(changed.code(), Some(HOST_KEY_UNKNOWN));
        assert!(changed.expect_error().contains("CHANGED"));

        // Trust the real key first so the failure is about authentication.
        let id = save(t, "SSH wrong pw", json!({"sshSecret": "not-the-password"})).await;
        let probe = t.app.post("/connect", json!({"sessionId": id})).await;
        assert_eq!(probe.code(), Some(HOST_KEY_UNKNOWN));
        trust(t, &id, &probe.0["data"]["fingerprint"]).await;
        let refused = t.app.post("/connect", json!({"sessionId": id})).await.expect_error();
        assert!(refused.starts_with("SSH authentication failed for "), "{refused}");
        assert!(refused.contains("Permission denied ("), "{refused}");
    });
}

#[test]
fn connection_test_works_for_unsaved_profiles_through_the_tunnel() {
    with_ssh(async |t| {
        let unknown = t.app.post("/test", json!({"profile": profile(t, "unsaved", json!({}))})).await;
        assert_eq!(unknown.code(), Some(HOST_KEY_UNKNOWN));
        let trusted = json!({"sshHostKey": unknown.0["data"]["fingerprint"]});
        let ok = t.app.post("/test", json!({"profile": profile(t, "unsaved", trusted)})).await.expect();
        assert_eq!(ok["ssh"], true);
        assert!(!ok["version"].as_str().unwrap().is_empty());
    });
}

#[test]
fn a_lost_tunnel_is_re_established_once_for_requests_arriving_together() {
    with_ssh(async |t| {
        let relay = Relay::start(format!("{}:{}", ssh_host(), ssh_port())).await;
        let id = save(t, "SSH relay", json!({"sshHost": "127.0.0.1", "sshPort": relay.port})).await;
        let sid = connect_trusting(t, &id).await;
        let before = relay.connections.load(Ordering::SeqCst);

        relay.cut();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let path = format!("/s/{sid}/databases");
        for r in futures_util::future::join_all((0..8).map(|_| t.app.get(&path))).await {
            r.expect();
        }
        assert_eq!(relay.connections.load(Ordering::SeqCst), before + 1);
        // The main connection comes back through the new tunnel as well.
        let r = t.app.post(&format!("/s/{sid}/exec"), json!({"statements": ["SELECT 1"], "database": t.db})).await;
        assert!(r.log().iter().any(|l| l.starts_with("/* Reconnected.")), "{r:?}");
        r.expect();

        // Disconnecting the session ends the SSH connection.
        t.app.post(&format!("/s/{sid}/disconnect"), json!({})).await.expect();
        tokio::time::timeout(std::time::Duration::from_secs(5), relay.idle()).await.expect("the SSH connection ends");
    });
}

/// A TCP relay whose connections can be cut, as a network failure would.
struct Relay {
    port: u16,
    connections: Arc<AtomicUsize>,
    open: Arc<AtomicUsize>,
    cut: Arc<std::sync::Mutex<CancellationToken>>,
}

impl Relay {
    async fn start(to: String) -> Relay {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = Relay { port: listener.local_addr().unwrap().port(), connections: Arc::default(), open: Arc::default(), cut: Arc::default() };
        let (connections, open, cut) = (relay.connections.clone(), relay.open.clone(), relay.cut.clone());
        tokio::spawn(async move {
            while let Ok((mut a, _)) = listener.accept().await {
                connections.fetch_add(1, Ordering::SeqCst);
                open.fetch_add(1, Ordering::SeqCst);
                let (open, cut, to) = (open.clone(), cut.lock().unwrap().clone(), to.clone());
                tokio::spawn(async move {
                    let mut b = TcpStream::connect(to).await.unwrap();
                    let _ = cut.run_until_cancelled(tokio::io::copy_bidirectional(&mut a, &mut b)).await;
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        relay
    }

    fn cut(&self) {
        std::mem::take(&mut *self.cut.lock().unwrap()).cancel();
    }

    async fn idle(&self) {
        while self.open.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}
