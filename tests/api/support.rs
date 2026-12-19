//! Shared fixtures: a backend on a random port, and a seeded test database with a connected session.
#![allow(dead_code)]

use mysql_async::prelude::Queryable;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use tokio::runtime::Runtime;
use zawsql::app::{App, Server};
use zawsql::options::AppOptions;

pub const TOKEN: &str = "test-token-0123456789";

/// Keeps the backends alive across tests (each test runs on a thread of its own).
static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| Runtime::new().unwrap());

pub fn block_on<T>(f: impl Future<Output = T>) -> T {
    RUNTIME.block_on(f)
}

pub fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// A response envelope of the API.
#[derive(Debug, Clone)]
pub struct Reply(pub Value);

impl Reply {
    pub fn ok(&self) -> bool {
        self.0["ok"] == true
    }
    pub fn error(&self) -> &str {
        self.0["error"].as_str().unwrap_or_default()
    }
    pub fn code(&self) -> Option<i64> {
        self.0["code"].as_i64()
    }
    pub fn log(&self) -> Vec<&str> {
        self.0["log"].as_array().unwrap().iter().map(|l| l.as_str().unwrap()).collect()
    }
    /// The data of a successful call.
    #[track_caller]
    pub fn expect(self) -> Value {
        assert!(self.ok(), "API call failed: {}", self.error());
        self.0["data"].clone()
    }
    /// The message of a failed call.
    #[track_caller]
    pub fn expect_error(self) -> String {
        assert!(!self.ok(), "the API call should fail: {}", self.0["data"]);
        self.error().to_string()
    }
}

/// A real backend on a random loopback port with a throwaway configuration directory.
pub struct TestApp {
    pub app: App,
    pub http: reqwest::Client,
    pub base: String,
    pub config_dir: PathBuf,
    server: Option<Server>,
}

impl TestApp {
    pub async fn start() -> TestApp {
        let config_dir = std::env::temp_dir().join(format!("zawsql-test-{}", zawsql::util::new_id()));
        let args = ["--no-browser", "--config", config_dir.to_str().unwrap(), "--token", TOKEN];
        let server = Server::start(AppOptions::parse(&args, None).unwrap()).await.unwrap();
        let app = server.app.clone();
        let base = format!("http://127.0.0.1:{}", app.port);
        TestApp { app, http: reqwest::Client::new(), base, config_dir, server: Some(server) }
    }

    /// `path` is below /api.
    pub async fn call(&self, method: &str, path: &str, body: Option<Value>) -> Reply {
        let mut req = self.http.request(method.parse().unwrap(), format!("{}/api{path}", self.base)).header("X-Token", TOKEN);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await.unwrap();
        assert!(res.status().is_success(), "{method} {path}: HTTP {}: {}", res.status(), res.text().await.unwrap());
        Reply(res.json().await.unwrap())
    }
    pub async fn get(&self, path: &str) -> Reply {
        self.call("GET", path, None).await
    }
    pub async fn post(&self, path: &str, body: Value) -> Reply {
        self.call("POST", path, Some(body)).await
    }
}

impl Drop for TestApp {
    fn drop(&mut self) {
        let server = self.server.take().unwrap();
        // Not on the runtime's own threads, where blocking isn't allowed.
        std::thread::scope(|s| s.spawn(|| block_on(server.stop())).join().unwrap());
        let _ = std::fs::remove_dir_all(&self.config_dir);
    }
}

pub struct TestServer {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
}

impl TestServer {
    pub fn get() -> Option<TestServer> {
        Some(TestServer {
            host: env("ZAWSQL_TEST_HOST")?,
            port: env("ZAWSQL_TEST_PORT").map_or(3306, |p| p.parse().unwrap()),
            user: env("ZAWSQL_TEST_USER").unwrap_or("root".into()),
            password: env("ZAWSQL_TEST_PASSWORD").unwrap_or_default(),
        })
    }

    /// A direct connection, not through the app.
    pub async fn connect(&self, user: &str, password: &str, db: Option<&str>) -> mysql_async::Result<mysql_async::Conn> {
        let opts = mysql_async::OptsBuilder::default()
            .ip_or_hostname(&self.host)
            .tcp_port(self.port)
            .user(Some(user))
            .pass(Some(password))
            .db_name(db)
            .prefer_socket(false);
        mysql_async::Conn::new(opts).await
    }
}

/// A uniquely named schema with test data, a backend and a connected session. Shared by the integration tests,
/// which run one at a time; everything is cleaned up after the last one.
pub struct TestDb {
    pub server: TestServer,
    pub db: String,
    pub app: TestApp,
    pub sid: String,
    pub profile_id: String,
    pub is_mariadb: bool,
    pub version: String,
    cleanup: Mutex<Vec<String>>,
}

/// Exclusive use of the [`TestDb`].
pub struct DbGuard {
    _turn: MutexGuard<'static, ()>,
    db: Arc<TestDb>,
}

impl std::ops::Deref for DbGuard {
    type Target = TestDb;
    fn deref(&self) -> &TestDb {
        &self.db
    }
}

/// Runs a test that needs the database server; does nothing when none is configured.
pub fn with_db<F: AsyncFnOnce(&TestDb)>(test: F) {
    static SHARED: Mutex<Weak<TestDb>> = Mutex::new(Weak::new());
    static TURN: Mutex<()> = Mutex::new(());
    let Some(server) = TestServer::get() else { return };
    let db = {
        let mut shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        shared.upgrade().unwrap_or_else(|| {
            let db = Arc::new(block_on(TestDb::create(server)));
            *shared = Arc::downgrade(&db);
            db
        })
    };
    let guard = DbGuard { _turn: TURN.lock().unwrap_or_else(|e| e.into_inner()), db };
    block_on(test(&guard));
}

impl TestDb {
    async fn create(server: TestServer) -> TestDb {
        let db = format!("zt_shop_{}", &zawsql::util::new_id()[..8]);
        let mut c = server.connect(&server.user, &server.password, None).await.unwrap();
        let version: String = c.query_first("SELECT VERSION()").await.unwrap().unwrap();
        c.query_drop(format!("CREATE DATABASE `{db}` CHARACTER SET utf8mb4")).await.unwrap();
        c.query_drop(format!("USE `{db}`")).await.unwrap();
        for sql in SEED {
            c.query_drop(*sql).await.unwrap();
        }
        // Allows creating a data-modifying function with binary logging enabled (MySQL 8 default).
        let _ = c.query_drop("SET GLOBAL log_bin_trust_function_creators = 1").await;
        c.query_drop("CREATE FUNCTION sneaky() RETURNS INT MODIFIES SQL DATA BEGIN INSERT INTO logs VALUES ('sneaky', 9, NOW()); RETURN 1; END")
            .await
            .unwrap();
        c.disconnect().await.unwrap();
        let mut t = TestDb {
            app: TestApp::start().await,
            db,
            sid: String::new(),
            profile_id: String::new(),
            is_mariadb: version.contains("MariaDB"),
            version,
            server,
            cleanup: Mutex::default(),
        };
        t.profile_id = t.save_session(json!({"name": "Test server"})).await;
        t.sid = t.connect(&t.profile_id).await;
        t
    }

    /// The last 8 characters of the database name, for unique names of users and the like.
    pub fn suffix(&self) -> &str {
        &self.db[self.db.len() - 8..]
    }

    /// Saves a session profile for the test server (`extra` overrides or adds fields) and returns its id.
    pub async fn save_session(&self, extra: Value) -> String {
        let mut p = json!({"host": self.server.host, "port": self.server.port, "user": self.server.user,
                           "password": self.server.password, "savePassword": true});
        p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        self.app.post("/sessions", p).await.expect()["id"].as_str().unwrap().to_string()
    }

    /// Connects a saved session and returns its sid.
    pub async fn connect(&self, profile_id: &str) -> String {
        self.app.post("/connect", json!({"sessionId": profile_id})).await.expect()["sid"].as_str().unwrap().to_string()
    }

    /// GET /s/{sid}/… on the shared session.
    pub async fn get(&self, path: &str) -> Reply {
        self.app.get(&format!("/s/{}{path}", self.sid)).await
    }
    /// POST /s/{sid}/… on the shared session.
    pub async fn post(&self, path: &str, body: Value) -> Reply {
        self.app.post(&format!("/s/{}{path}", self.sid), body).await
    }

    /// Executes statements through the API on the shared session, in the test database.
    pub async fn exec(&self, statements: &[&str]) -> Value {
        self.post("/exec", json!({"statements": statements, "database": self.db})).await.expect()
    }

    /// A direct connection to the test database, not through the app.
    pub async fn root(&self) -> mysql_async::Conn {
        self.server.connect(&self.server.user, &self.server.password, Some(&self.db)).await.unwrap()
    }
    /// Runs a statement on a direct connection.
    pub async fn exec_root(&self, sql: &str) {
        let mut c = self.root().await;
        c.query_drop(sql).await.unwrap();
        c.disconnect().await.unwrap();
    }
    /// The first value of a query on a direct connection, as text.
    pub async fn scalar(&self, sql: &str) -> Option<String> {
        let mut c = self.root().await;
        let row: Option<mysql_async::Row> = c.query_first(sql).await.unwrap();
        c.disconnect().await.unwrap();
        match row?.unwrap().swap_remove(0) {
            mysql_async::Value::NULL => None,
            mysql_async::Value::Bytes(b) => Some(String::from_utf8(b).unwrap()),
            v => Some(v.as_sql(true)),
        }
    }

    /// Registers an extra object to drop at the end: "DATABASE `name`", "USER 'u'@'h'", "ROLE 'r'".
    pub fn cleanup_later(&self, object: impl Into<String>) {
        self.cleanup.lock().unwrap().push(object.into());
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        // First the connections: an open transaction (of a test that failed) would hold up DROP DATABASE.
        let app = &self.app.app;
        std::thread::scope(|s| {
            s.spawn(|| {
                block_on(async {
                    app.imports.close().await;
                    app.connections.disconnect_all().await;
                })
            });
        });
        let mut objects = vec![format!("DATABASE `{}`", self.db)];
        objects.append(&mut self.cleanup.lock().unwrap());
        let server = &self.server;
        std::thread::scope(|s| {
            s.spawn(|| {
                block_on(async {
                    let Ok(mut c) = server.connect(&server.user, &server.password, None).await else { return };
                    for o in objects {
                        let (kind, name) = o.split_once(' ').unwrap();
                        let _ = c.query_drop(format!("DROP {kind} IF EXISTS {name}")).await;
                    }
                    let _ = c.disconnect().await;
                })
            });
        });
    }
}

/// A file of the repository.
pub fn repo_file(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
}

// Works on MySQL 8.0/8.4 and MariaDB 10.11/11.x.
const SEED: &[&str] = &[
    "CREATE TABLE customers (
       id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
       name VARCHAR(100) NOT NULL,
       email VARCHAR(255) NULL DEFAULT NULL,
       balance DECIMAL(10,2) NOT NULL DEFAULT 0,
       status ENUM('active','blocked') NOT NULL DEFAULT 'active',
       avatar BLOB NULL,
       is_vip BIT(1) NOT NULL DEFAULT b'0',
       created_at DATETIME(3) NOT NULL DEFAULT CURRENT_TIMESTAMP(3),
       birthday DATE NULL,
       notes TEXT NULL,
       UNIQUE KEY uq_email (email),
       KEY idx_name (name(20))
     ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COMMENT='Customer list'",
    "CREATE TABLE orders (
       id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
       customer_id INT UNSIGNED NOT NULL,
       total DOUBLE NOT NULL,
       t TIME NULL,
       CONSTRAINT fk_orders_customer FOREIGN KEY (customer_id) REFERENCES customers (id) ON DELETE CASCADE
     ) ENGINE=InnoDB",
    "CREATE TABLE logs (msg VARCHAR(200), level TINYINT, at DATETIME) ENGINE=InnoDB",
    r"INSERT INTO customers (name, email, balance, status, avatar, is_vip, birthday, notes) VALUES
       ('Alice', 'alice@example.com', 120.50, 'active', 0xDEADBEEF, b'1', '1990-05-01', 'line1\nline2'),
       ('Bob', NULL, 0, 'blocked', NULL, b'0', NULL, NULL),
       ('Zoë Ünicode', 'zoe@example.com', -5.25, 'active', NULL, b'0', '2001-12-31', 'Ünïcødé ✓')",
    "INSERT INTO orders (customer_id, total, t) VALUES (1, 99.99, '12:30:00'), (1, 1.5, '-01:00:00'), (3, 1e20, NULL)",
    "INSERT INTO logs VALUES ('hello', 1, '2024-01-01 10:00:00'), ('hello', 1, '2024-01-01 10:00:00'), ('bye', 2, NULL)",
    "CREATE VIEW v_orders AS SELECT o.id, c.name, o.total FROM orders o JOIN customers c ON c.id = o.customer_id",
    "CREATE PROCEDURE top_customers(IN n INT) BEGIN SELECT * FROM customers ORDER BY balance DESC LIMIT n; SELECT COUNT(*) AS cnt FROM orders; END",
    "CREATE TRIGGER trg_orders_bi BEFORE INSERT ON orders FOR EACH ROW BEGIN IF NEW.total < 0 THEN SET NEW.total = 0; END IF; END",
    "CREATE TABLE sales (id INT NOT NULL, sold DATE NOT NULL, PRIMARY KEY (id, sold))
     PARTITION BY RANGE (YEAR(sold)) (PARTITION p2023 VALUES LESS THAN (2024) COMMENT 'old', PARTITION pmax VALUES LESS THAN MAXVALUE)",
    "INSERT INTO sales VALUES (1, '2023-05-01'), (2, '2026-01-01')",
];
