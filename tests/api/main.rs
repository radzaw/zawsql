//! Tests of the HTTP API against a running backend. Most need a MySQL or MariaDB server, configured with
//! ZAWSQL_TEST_HOST, ZAWSQL_TEST_PORT, ZAWSQL_TEST_USER and ZAWSQL_TEST_PASSWORD (an account with full privileges:
//! tests create databases, users and functions); without ZAWSQL_TEST_HOST they pass without doing anything.

mod binlog;
mod browse;
mod claude;
mod edit_and_query;
mod explain;
mod fragmentation;
mod health;
mod host;
mod import;
mod insight;
mod maintenance;
mod monitor;
mod multi_run;
mod native;
mod read_only;
mod replication;
mod server_settings;
mod session_import;
mod ssh;
mod support;
mod transactions;
mod users;
mod xlsx;
