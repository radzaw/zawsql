# <img src="assets/icon/png/zawsql-64.png" width="40" height="40" alt="" align="top"> ZawSQL

A lightweight MySQL / MariaDB desktop client in the spirit of HeidiSQL, written in Rust.

The backend is a small local web server ([axum](https://github.com/tokio-rs/axum)) that talks to the database (via [mysql_async](https://github.com/blackbeam/mysql_async)). The UI is plain HTML/CSS/JS embedded in the executable, shown in a **native window** with the operating system's own web view: WebView2 on Windows, WKWebView on macOS and WebKitGTK on Linux. Its title bar follows the light or dark theme, and closing it quits the app. Where the web view isn't available (WebKitGTK not installed, or no display), ZawSQL falls back to a chromeless app-mode window of an installed Chromium browser (Chrome, Edge, Chromium or Brave).

![ZawSQL main window: object tree, database tab listing all tables with rows, size, engine and collation, and the SQL log](docs/database-view.webp)

## Features

- **Session manager**: saved connections (TCP/IP or Unix socket), SSL modes, compression, database filter, connection test. Saved passwords are encrypted (AES-GCM) with a per-user key.
- **Session import** (session manager › Import…): brings saved sessions over from **HeidiSQL**, **DBeaver** and **MySQL Workbench**. ZawSQL looks in each tool's usual place (the Windows registry for HeidiSQL; the DBeaver workspace, including Flatpak and Snap installs; Workbench's connections.xml), or reads files you choose: HeidiSQL's File › Export settings or portable_settings.txt, DBeaver's data-sources.json with credentials-config.json, or Workbench's connections.xml.
  - Carried over: host, port, user, password where the tool stored one (HeidiSQL's encoded passwords, DBeaver's encrypted credentials), SSH tunnels with their key file or password, SSL, compression, database filter, colors (HeidiSQL), production and read-only flags (DBeaver) and comments. Folders become part of the name ("Customers / Acme prod").
  - A preview lists every session with what came along and what didn't (for example a PuTTY .ppk key, or Workbench passwords, which stay in the system keychain). PostgreSQL, SQL Server and other non-MySQL sessions are listed as skipped. Sessions you already have are recognised and not selected, and names are made unique. Nothing is changed in the other tool, and passwords go straight into ZawSQL's encrypted session store without passing through the page.
- **SSH tunnels** (session manager › SSH tunnel): connect through an SSH server, authenticating with a password or a private key (file path or pasted key, optionally with a passphrase). The MySQL host and port are then entered as seen from the SSH server.
  - On first contact ZawSQL shows the server's host key fingerprint and asks you to trust it. If the key ever changes, the connection is refused with a man-in-the-middle warning.
  - SSH passwords and passphrases are encrypted like database passwords and never logged.
  - A dropped tunnel is re-established automatically on the same local port.
- **Session colors and production mark** (session manager):
  - **Color:** pick a color per session. The tree shows a colored stripe and tint, a line runs above the tabs, and the status bar shows it.
  - **"Production server":** adds a PROD badge, a PRODUCTION status-bar marker and `[PRODUCTION]` in the window title. Every change asks for confirmation first: data- or schema-changing statements in query tabs (read-only queries run without asking), grid edits, structure and routine saves, Run SQL file, create database and user-manager changes. The dialog lists the statements and offers "don't ask again until I reconnect".
  - **Every session:** `UPDATE`/`DELETE` without a `WHERE` clause asks before running. This can be switched off in Preferences.
- **Read-only mode** (a checkbox per session in the session manager): nothing can be changed through that connection. The tree and status bar show a red READ-ONLY badge, and editing, structure saving, drop/truncate/rename, Run SQL file and kill are disabled. The backend enforces it in two layers:
  1. Only `SELECT`, `WITH`, `SHOW`, `DESCRIBE`, `EXPLAIN`, `USE`, `TABLE`, `VALUES` and `HELP` statements may run. `SET`, `CALL`, DDL, `INTO OUTFILE` and executable `/*! */` comments (and MariaDB's `/*M! */`) are refused, as are data changes hidden in `WITH … DELETE` or several statements packed into one. Each statement is checked both as if backslashes escape quotes and as if they don't (`NO_BACKSLASH_ESCAPES`), so `'\'` can't hide a second statement on servers using either mode.
  2. The connection runs with `SET SESSION TRANSACTION READ ONLY`, so MySQL itself also rejects writes that the first layer can't see, such as a stored function called from a `SELECT` that modifies data.
- **Object tree**: sessions › databases › tables, views, procedures, functions, triggers, events, with sizes. Database/table filter boxes, keyboard navigation, context menus.
- **Host tab**: databases with sizes, session/global variables, status, process list (auto-refresh, kill).
- **Variable editor** (Host tab › Variables: double-click or right-click › Edit value…): change a global value with `SET GLOBAL`, `SET PERSIST` or `SET PERSIST_ONLY` (MySQL 8), reset it to `DEFAULT`, or remove a persisted value. The **Set by** column shows where each global value comes from (default, config file, command line, SET GLOBAL, SET PERSIST), with the default value (MariaDB) and the allowed range; variables changed from their default are highlighted, and **Changed only** lists just those.
- **Event scheduler** (Host tab › Events): whether the scheduler is running, with a button to turn it on or off, and the events of every database with their schedule in words, the next run (estimated, in the event's time zone), the last run and what happens after it. Enable, disable or drop events (several at once), or double-click one to edit it.
- **Error log** (Host tab › Error log): the server's error log on MySQL 8.0.22 and later (from `performance_schema.error_log`), newest first, with counts and filters per priority (System, Error, Warning, Note), period and text, and export. On MariaDB and older MySQL, which don't expose it through SQL, the panel says so and names the log file.
- **InnoDB status** (Host tab › InnoDB): `SHOW ENGINE INNODB STATUS` made readable. Tiles show the history list length, active transactions, checkpoint age, buffer pool hit rate and rows read per second. Findings flag purge falling behind, lock waits, long transactions, long latch waits, pending I/O, a low hit rate, queries queued to enter InnoDB, and the latest deadlock or foreign key error. Each section opens to its key figures above the server's own text; refresh by hand or every 5–30 s, or copy the whole text.
- **Fragmentation** (Host tab › Fragmentation): every table's free (allocated but unused) space across the server, with its share of the table, filtered by size (any, 1 MiB … 1 GiB free) and share (5–50 %), database and text. Tiles total the fragmented tables, free and reclaimable space and how much data a rebuild copies. MySQL 8 caches these statistics for `information_schema_stats_expiry` (a day by default); **Refresh statistics** reads the current figures from the storage engine. **Optimize all** runs `OPTIMIZE TABLE` on every listed table one at a time (confirmed, with progress, Stop and the result per table, optionally `LOCAL` so it isn't replicated), then re-reads the figures; right-click optimizes only the selected tables. Engines without `OPTIMIZE`, and InnoDB tables in the shared system tablespace (`innodb_file_per_table` off), are listed but skipped. Unavailable in read-only sessions.
- **Server monitor** (Host tab › Monitor): live charts of queries per second by type, connections, network traffic, row operations and problem indicators (slow queries, temp tables on disk, aborted connects), refreshed every 1–10 s over a 1, 5 or 15 minute window. Headline tiles show QPS, connection use against `max_connections`, running threads, buffer pool hit rate and fill, and uptime. Hover or use the arrow keys for exact values. A table view lists current, average and peak of every series, and the active-queries list flags queries slower than `long_query_time` and can kill them (disabled in read-only sessions). The monitor's own polling is subtracted from the numbers and not written to the SQL log. On MariaDB, which has no `Innodb_rows_*` counters, row operations come from the `Handler_*` counters.
- **Slow query and lock insight** (Host tab › Performance), refreshed automatically or on demand:
  - **Top queries:** every statement shape the server ran, from `performance_schema` statement digests. Shows executions, total time with its share, average and slowest run, rows examined and returned per call, and last seen. Sort by any of them and filter by text or database. System statements (including ZawSQL's own metadata queries) are hidden unless you ask. Notes flag queries that use no index, join without an index, create temp tables on disk, examine far more rows than they return, or fail. **Start measuring** shows only what runs from that moment on, to find what's slow right now rather than since the server started. The detail pane shows the formatted query (a real example on MySQL 8) with all counters, and can open it, or its EXPLAIN, in a query tab. **Reset statistics** clears the digests. When `performance_schema` is off (MariaDB's default), the panel says how to turn it on.
  - **Locks & transactions:** row lock waits showing who waits, for how long, which lock on which table, index and row, and who blocks it (its statement, or "idle in transaction for 2 min"). Also metadata lock waits, such as an `ALTER TABLE` stuck behind an open transaction, with the holder on MySQL. Open transactions are listed with age, rows locked and changed, and idle ones holding locks are highlighted. The latest deadlock comes from `SHOW ENGINE INNODB STATUS`. Every blocker and transaction has a **Kill** button (confirmed; unavailable in read-only sessions). Works on MySQL 8 (`data_lock_waits`) and on MariaDB and MySQL 5.7 (`INNODB_LOCK_WAITS`).
  - **Slow query log:** the newest entries of `mysql.slow_log` when the server logs to a table. Otherwise the current settings and the statement that enables it.
  - Nothing here is written to the SQL log, so polling doesn't flood it.
- **Server health report** (Host tab › Health, Tools › Server health report, or right-click a session): about 35 checks of the server in one go, sorted into Configuration, Schema, Indexes, Security, Replication and Workload. Each finding says what is wrong, why it matters and how to fix it, often with the SQL to do it (Copy, or Open in query tab to review and run; nothing runs by itself). A "Fix first" list puts critical problems and warnings at the top, and the filters show only critical problems, warnings, notes or passed checks.
  - **Configuration:** end-of-life server versions, a buffer pool smaller than the data (still the 128 MiB default?) and its hit rate, a redo log smaller than an hour of writes, connections near or at max_connections, temporary tables on disk, the thread cache, crash safety (innodb_flush_log_at_trx_commit, sync_binlog), strict SQL mode, the default character set, binary log, slow query log, performance_schema and innodb_file_per_table.
  - **Schema:** tables without a primary key, MyISAM / Aria / MEMORY tables, auto-increment columns running out of values, tables with a lot of unused space, and legacy character sets (latin1, utf8mb3).
  - **Indexes:** redundant indexes (a leading part of another index; unique indexes only as exact duplicates), indexes unused since the server started (to make invisible first), and statements that ran without a usable index.
  - **Security:** anonymous accounts, accounts without a password, administrators who can log in from any host, the deprecated mysql_native_password on MySQL, LOAD DATA LOCAL, TLS not available or not required, and a "test" database.
  - **Replication and workload:** stopped or lagging replicas and replication advice; slow queries, joins without an index, row lock waits, deadlocks, failed connection attempts and table lock contention (only judged when the server has had enough activity).
  - **Save as HTML** writes the whole report as one self-contained page (light and dark) to keep or share. Accounts the user can't read (no SELECT on mysql.user) or a disabled performance_schema are listed as not checked instead of failing the report.
- **Replication status** (Host tab › Replication), refreshed every 2–30 s:
  - **As a replica**, for each channel (MySQL) or named connection (MariaDB): a verdict ("In sync", "12 s behind", "Stopped by an error (1062)"). It shows the receiver (IO) and applier (SQL) threads with their states, the lag with a 15-minute chart (a configured `SQL_Delay` counts as expected lag), the source and its server id/UUID, and how far events were received and applied (binary log file and position, relay log, received/executed GTID sets, MariaDB's GTID positions). Also parallel mode, retried transactions and replication filters.
  - **Errors** are shown with their number, time and message. On MySQL's multi-threaded replicas that means the failing worker's real error (for example *Duplicate entry*) and the failed GTID, not just "Coordinator stopped". **Start replication / Stop replication** buttons (`START/STOP REPLICA`, for the channel) are confirmed, warn on production sessions and are unavailable in read-only sessions.
  - **Skip failed transaction…** (on an applier error): skips the transaction the applier stopped on and starts the applier again. With MySQL GTIDs on it commits an empty transaction with the failed GTID, and refuses if the applier now stops on a different one than shown; otherwise, and on MariaDB, it uses the skip counter. **Show in relay log** opens the relay log at that position with the failed transaction highlighted, to see what would be skipped.
  - **As a primary:** the binary log position, executed GTIDs (MariaDB: GTID binlog position), how long binary logs are kept, semi-synchronous replication, the connected replicas (connection, user, address, connected for, state) and the registered ones (server id, host, port, UUID).
  - **Advice:** a writable replica, a read-only primary, a binlog format other than ROW, `sync_binlog` ≠ 1, GTIDs off, or file/position-based replication on MariaDB.
- **Binary log viewer** (Host tab › Binary log, or Browse binary log in the Replication view): the events of the binary log files and of each replica channel's relay log (`SHOW BINLOG EVENTS` / `SHOW RELAYLOG EVENTS`), a page of 100–5,000 at a time, from the start of a file or any event's position, with previous and next page and file. Events are grouped into transactions by their GTID (MySQL and MariaDB), row events show their table, and the log's own events can be hidden. Filter by text, open a statement in a query tab, copy a GTID, or export. With row-based logging the row values aren't shown (`mysqlbinlog -v` decodes them).
  - Works with MySQL 8.0/8.4 (`SHOW REPLICA STATUS`, `SHOW BINARY LOG STATUS`, `SHOW REPLICAS`) and MariaDB (`SHOW ALL REPLICAS STATUS`, `SHOW BINLOG STATUS`, `SHOW REPLICA HOSTS`), falling back to the older `SLAVE`/`MASTER` statements.
- **Database tab**: all objects with rows, size, dates, engine, collation and comment.
- **Table tab**: structure editor for columns, indexes, foreign keys and options. It shows live **CREATE / ALTER code** and saves with a single ALTER. Views, routines, triggers and events open in a code editor.
- **Partition editor** (Table tab › Partitions): RANGE, RANGE COLUMNS, LIST, LIST COLUMNS, (LINEAR) HASH and (LINEAR) KEY, with a partition list (values, comments, row counts and sizes) or a partition count.
  - Appending RANGE/LIST partitions uses `ADD PARTITION`. Every other change redefines the partitioning, so MySQL refuses changes that would leave rows without a partition instead of silently deleting them.
  - **Subpartitions** for RANGE and LIST partitioning, by (LINEAR) HASH or (LINEAR) KEY: either a number per partition, named by the server (`p0sp0`, `p0sp1` …), or your own names for each partition's subpartitions. A partition added at the end gets its subpartitions with `ADD PARTITION`; changing the subpartitioning redefines it. Problems the server would refuse, such as different numbers of subpartitions per partition, a name used twice, or KEY without columns, are shown in the editor and stop the save.
  - **Options per partition and subpartition** (the Options button of each partition): comment, `DATA DIRECTORY`, `INDEX DIRECTORY`, `MAX_ROWS`, `MIN_ROWS` and `TABLESPACE`. They are read from `SHOW CREATE TABLE`, because information_schema doesn't report them. In a subpartitioned table, the partition's options are the defaults its subpartitions inherit, and each named subpartition can override them. The server itself stores them that way.
  - Changing the options, comments or subpartitions of an existing partition rebuilds only that partition (`REORGANIZE PARTITION`). New partitions at the end still use `ADD PARTITION`.
  - The editor checks what the server would refuse: rows that aren't whole numbers, and `INDEX DIRECTORY` on InnoDB (only MyISAM and Aria support it). The engine is shown but not editable per partition: MySQL and MariaDB require all partitions to use the table's engine. MariaDB ignores `TABLESPACE` for partitions.
  - Tables the editor can't model are shown read-only so nothing is lost: HASH/KEY partitions with names or options of their own, different numbers of subpartitions per partition, or a partition clause that can't be read.
- **User manager** (Tools menu, toolbar, or right-click a session): list, add, clone, rename and delete accounts. Set passwords, account lock and resource limits. Edit privileges on the global, database, table, column and routine level (including MySQL 8 dynamic privileges and `WITH GRANT OPTION`) and granted roles.
  - Changes become minimal `GRANT`/`REVOKE`/`ALTER USER` statements, shown in an SQL preview before saving.
  - Passwords never reach the SQL log or query history.
  - Read-only sessions can view accounts but not change them.
- **Table maintenance** (Tools menu, or right-click a database, a table or a selection in the Database tab): run Check, Analyze, Checksum, Optimize or Repair, with their options (QUICK, EXTENDED, LOCAL, …), on any set of tables.
  - Tables run one at a time, with progress and a Stop button. The server's messages appear in a grid you can copy or export.
  - Read-only sessions allow only Check and Checksum; production sessions ask before the others.
- **Data tab**: virtualized grid with paging, sorting, WHERE filter, quick search and quick filters. WHERE filters that ran are remembered per table (the last 20, most recent first) and offered again from the **Recent** drop-down next to the filter, or with Alt+↓ in the filter box. You can edit in place (enum dropdowns, multi-line editor), insert, delete and set NULL. It works on tables without a primary key too. Selecting a cell outlines the other cells in its column that hold the same value. **Columns** can be dragged to another place and hidden (right-click a column header, or Choose columns… for a list with a filter); the layout is remembered per table, and query results can be rearranged the same way. Hidden columns are left out of the query (`SELECT a, b, c` instead of `SELECT *`), so wide text and BLOB columns you don't look at aren't read; key columns are still read for editing, and a table without a unique key is read whole.
  - **Full text on hover:** when a value doesn't fit its cell (cut off, or shown with ¶ for line breaks), resting the mouse on it shows the whole text with its line breaks, the number of characters and lines, and JSON indented. Very long values show the first 4,000 characters. The same works in query results.
  - **Follow foreign keys:** foreign key columns have a link icon in the header and dotted-underlined values. Ctrl+click a value to open the row it references: the referenced table opens in the Data tab, filtered to that row (in another database too). Right-click a row for **Go to …** (each foreign key, including composite ones) and **Rows referencing this row** (the child tables whose foreign keys point here, filtered to this row's children). A key pointing at its own table (`parent_id`) just changes the filter. **Back** (Alt+←) returns to the table you came from with its earlier filter; picking a table in the tree starts over. NULL keys lead nowhere and are disabled. These filters aren't added to the table's recent filters.
- **Query tabs**: SQL editor with syntax highlighting, line numbers and autocompletion (tables, columns incl. aliases, keywords, functions). **Parameter hints**: typing `(` or `,` in a call shows the function's signature with the current argument highlighted, for built-in functions and for the stored procedures and functions of the database (with their IN/OUT parameters and return type). Ctrl+Shift+Space shows it again, Esc hides it. **Brackets**: the bracket at the caret and its partner are outlined (an unmatched one in red), and typing `(`, `[` or a quote adds the closing one, wraps a selection, or steps over a closer that is already there (switch it off in Preferences). **Find and replace** (Ctrl+F, Ctrl+H): a find bar marks every match and counts them ("3 of 17"), with match case, whole word and regular expressions (`$1` and `\n` in the replacement); Enter and F3 go to the next match, Shift+Enter and Shift+F3 to the previous one, and Replace all is a single undo step. **Go to line** (Ctrl+G) takes a line or line:column. Run all, the selection or the current statement. Supports `DELIMITER` and multiple result sets, has a Stop button and query history. Tabs are restored on the next start.
- **Query parameters**: write `:name` placeholders in a query tab (`WHERE created >= :from AND status = :status LIMIT :n`), and running it asks for their values first. They are highlighted in the editor and kept as written (also in saved queries and the history). Only the statements that run have their placeholders filled in.
  - Each value has a type: **Text** (quoted and escaped), **Number** (checked), **NULL**, or **SQL as written** for lists like `1, 2, 3` or expressions like `NOW() - INTERVAL 1 DAY`. A placeholder after LIMIT or OFFSET starts as Number.
  - A preview shows the statement with the values filled in. The production and WHERE-less confirmations and the SQL log see that final statement.
  - Values are remembered per name across tabs, with the recent ones offered as suggestions. Placeholders in strings, comments and quoted names are left alone, as are labels (`lbl: LOOP`) and `:=` assignments. Explain asks for them too, and the formatter keeps them intact.
- **Manual commit (transactions)** per query tab (the Auto-commit / Manual commit toolbar button, or Query › Manual commit): the tab gets its own connection with autocommit off, so its changes stay in a transaction until **Commit** or **Rollback**. Other tabs, the Data tab and other users see them only after the commit.
  - The toolbar shows "Transaction open · 3 changes · 2 min", the tab gets an orange dot, and a transaction open longer than 5 minutes turns red, since its locks may block others. Edits in the tab's result grid join the transaction. Commits on production servers ask first.
  - It also follows what statements do: `COMMIT` / `ROLLBACK` typed in the editor end the transaction, DDL and other statements that commit implicitly (CREATE, ALTER, TRUNCATE, GRANT, LOCK TABLES …) say that they committed the open changes, `SET autocommit` can't silently switch the tab out of manual mode, and a deadlock that rolled everything back is reported.
  - Closing the tab, switching back to auto-commit or disconnecting asks whether to commit or roll back first. Closing the window rolls back (ZawSQL asks first). If the server drops the connection, the next run says the transaction was rolled back instead of running on a fresh connection.
  - Preferences › New query tabs: auto-commit, manual commit, or manual commit on production servers only.
- **Run on several servers** (the server button in the query toolbar, Query › Run on several servers, or Ctrl+Alt+F9): runs the editor's statements (or the selection) on the saved sessions you pick, for example the same check or migration on every shard or environment.
  - The picker has a filter, shows which sessions are connected, production or read-only, and remembers the last choice. A database name applies to all of them; otherwise each uses its default.
  - A connected session runs on a connection of its own, so the password you typed is used and its tabs aren't disturbed. Other sessions are connected for the run with their saved settings (SSH tunnel included) and disconnected afterwards; a session without a saved password has to be connected first. Up to 4 servers run at once, and Stop stops them all.
  - Statements that change anything ask first and list the servers, production ones on top. Read-only sessions refuse changes as usual, and :name parameters are asked for once.
  - Results come back combined: one result per statement with a **Server** column in front (servers whose columns differ get their own result), plus a **Servers** summary with each one's status, statement count, rows, affected rows, time and first error. Each server's statements appear in the SQL log under an `/* On "name" */` line.
  - **Server groups:** save the selected servers (and the database) under a name, such as "EU shards" or "All production", with **Save as group…** in the dialog. One click on a group selects its servers again; × deletes it. Run on a group directly with **Query › Run on group**, or by right-clicking the server button in the query toolbar: there's no server picker, and changes still ask first. Sessions deleted later are skipped, and the group's tooltip says how many.
- **Editable query results**: when a result's table columns all come from one table and include its primary/unique key, you can edit, insert and delete rows right in the result grid (aliased columns work too; computed columns stay read-only). The header shows "Editable: db.table", or "Read-only" with the reason as a tooltip.
- **Ask Claude** (the Ask Claude button in a query tab, Ctrl+K, or Query › Ask Claude to write SQL…): describe a query in words and [Claude Code](https://claude.com/claude-code) writes the SQL. ZawSQL runs the `claude` command line (`claude -p`), so it uses your own Claude subscription login: `ANTHROPIC_API_KEY` is removed from its environment, so nothing is billed to an API key. Install Claude Code and sign in once by running `claude` in a terminal.
  - Sent along: the server type and version, the current database name and, unless you untick it, its table and column names with types, keys and foreign keys (never row data). Optionally the selected SQL, or the whole editor, for Claude to change ("add a date filter", "turn this into a LEFT JOIN"). Read-only sessions ask for SELECT statements only.
  - The answer goes into the editor, replacing the SQL it was asked to change, or at the caret, as one undo step. Nothing is run, so the usual confirmations still apply when you run it. Claude Code runs with no tools, in an empty folder of its own, and can be cancelled while it writes. Recent requests are offered again.
  - Preferences › Ask Claude model (Claude Code default, Sonnet, Opus or Haiku) and Claude Code path (found automatically on PATH, in `~/.local/bin` and in npm's global folder).
  - **Explain error:** when a statement fails, the message bar offers **Explain error**. Claude says what the error means for this statement, the likely cause and the fix. A corrected statement can replace the failed one in the editor (one undo step). Sent: the statement as it ran, the error message and, unless you untick it, the database's table and column names.
  - **Explain with Claude** (Plan tab of Visual EXPLAIN): Claude describes how the server runs the statement, what is slow or risky, and what to change (indexes, rewrites, ANALYZE TABLE), with suggested SQL opened in a new query tab. Sent: the statement, `EXPLAIN FORMAT=JSON`, the `EXPLAIN ANALYZE` output if you ran Analyze, ZawSQL's own findings and, unless you untick it, the `CREATE TABLE` of each table in the plan (up to 12).
  - Both open at once and can take follow-up questions. No row data is sent, and nothing Claude suggests is run.
- **Visual EXPLAIN** (the Explain button in a query tab, Ctrl+Shift+E, or Query › Explain current statement): explains the statement at the cursor and shows the plan in a **Plan** tab next to the results.
  - **What to look at first:** full table scans (with whether an index exists but isn't used), full index scans, joins without an index (hash join / block nested loop), rows read and then mostly thrown away, filesorts, temporary tables, dependent subqueries that run once per outer row, and, after Analyze, row estimates that were far off (stale statistics). Click a finding to jump to the step.
  - **Diagram:** every SELECT, operation (join, sort, group, distinct, union) and table as a card. Each table card shows its access type in words and colour (*Unique key lookup*, *Index range scan*, *Full table scan* …), the index used (or the ones it could have used), what it is matched on, rows per scan and how many are kept, its share of the estimated cost, and its condition. Derived tables and subqueries are nested where they belong.
  - **Analyze (runs it)**, for SELECT statements only: MariaDB's `ANALYZE FORMAT=JSON` adds actual rows, loops and time to the diagram. MySQL's `EXPLAIN ANALYZE` becomes a **Measured** view of every step with its time, estimated vs. actual rows and loops.
  - **Table** (classic EXPLAIN), **JSON** (the raw plan) and the optimizer's notes, including the query as MySQL rewrote it.
  - **Suggested indexes:** for a table the plan scans, joins through a join buffer, or reads mostly to throw away, a candidate `ALTER TABLE … ADD INDEX`: the columns its condition compares for equality first, then one range column (or the ORDER BY columns), plus the column another table looks it up by in a join. It is checked against the table, so unknown columns are dropped, TEXT/BLOB columns get a prefix, and an existing index with the same leading columns is named instead ("the optimizer chose not to use it"). Copy it, or open it in a query tab to review; nothing runs by itself. Conditions on functions, under OR, `<>` and `LIKE '%…'` are left out, since an index can't serve them.
  - Runs on the session's own connection, so temporary tables and session variables count. Works with MySQL and MariaDB, whose plan formats differ; the Performance panel's EXPLAIN button opens a top query's example here.
- **Statement statistics** (Query › Measure statement statistics): after a run, a **Statistics** result tab shows what each statement did on the server: rows read by index and by scan, rows written, updated and deleted, temporary tables (and how many went to disk), sorted rows and joins without an index, with notes such as "read 50,001 rows to return 3". The totals appear in the message bar. They come from the session's status counters before and after each statement, with the cost of reading the counters taken off and not counted in the duration. The first 50 statements of a run are measured.
- **SQL formatter** (Ctrl+Shift+F, the Format button in query tabs and in the view/routine code editor, or Query › Format SQL): formats the selection, or the whole editor when nothing is selected.
  - **Layout:** one clause per line; select lists and `SET`/`ORDER BY` lists on one line when they fit, else one item per line. Joins are indented with their `ON` conditions, and `WHERE`/`HAVING` conditions go one per line (the `AND` of `BETWEEN` excepted). Subqueries, CTEs and derived tables become indented blocks, and long `CASE` expressions are laid out.
  - **DDL and stored programs:** `CREATE TABLE` gets one definition per line and `ALTER TABLE` one change per line. Procedures, functions, triggers and events are laid out by block (`BEGIN … END`, `IF / ELSEIF / ELSE`, `CASE`, `LOOP`, `WHILE`, `REPEAT`, labels, handlers), with or without `DELIMITER`.
  - **Keyword case:** UPPERCASE, lowercase or as typed; indent of 2 or 4 spaces or a tab (Preferences). Names are never re-cased (`FROM status`, `INSERT INTO user`, `t.order`), since table names are case-sensitive on Linux; columns named like keywords keep their case too.
  - **Safe by construction:** comments, strings, quoted names, `/*! … */` and optimizer hints are kept, and a space before a function's `(` is never added or removed (it changes how MySQL parses the call). Before replacing anything, the formatter re-reads its own output and checks that it is the same SQL token for token. If not, it leaves the text alone and says so. Undo restores the original, and the caret stays on the same character.
- **Saved queries and snippets** (the bookmark and library buttons in a query tab, or the Query menu):
  - **Ctrl+S** saves the tab's SQL to the library with a name, an optional folder (`Reports/Monthly`) and a description. The tab is then linked to that query: it takes the query's name, shows a modified mark while the editor differs, and Ctrl+S updates it. Ctrl+Shift+S saves a copy.
  - The side panel lists saved queries by folder, with a filter that searches names, folders, descriptions and SQL. Double-click opens a query (or switches to the tab already showing it). The context menu can also open it in a new tab, run it, insert it at the cursor, edit, duplicate or delete it.
  - **Snippets** are reusable fragments with a trigger word: type `sel` and press **Tab** to expand it. Tab then moves through its fields (`${1:table}`, `${2:*}`, …), Shift+Tab goes back and Esc finishes. Snippets can use the table and database selected in the tree, today's date, and the selected text (double-clicking `tx` in the panel wraps the selection in a transaction). Triggers also appear in autocompletion. Twelve common snippets are included; you can edit or delete them, add your own, and restore the defaults.
  - The library is stored in `library.json` in the configuration directory, and the previous version is kept as `library.json.bak`. Several windows can change it at the same time: a window that saves over a newer version takes it and applies its change to it, so no change is lost. Import and export (JSON) let you share it or move it to another machine; importing merges and skips duplicates.
- **Export / import**: dump a database or selected tables to SQL (structure, data, routines, triggers, events). Export grid rows as CSV, TSV, SQL, JSON, Markdown or HTML. In CSV files, text that a spreadsheet would run as a formula (starting with `=`, `+`, `-` or `@`) gets a leading `'` unless you turn this off; numbers stay numbers. Run large SQL files with a progress dialog.
- **CSV / Excel import wizard** (File or Tools menu, or right-click a database or table):
  - **File:** CSV, TSV and text files in any encoding (detected from the BOM or the content; Windows-1250/1252, ISO-8859-x and UTF-16 can be picked), with the delimiter (comma, semicolon, tab, pipe) and quoting detected. Quoted fields may contain delimiters, doubled quotes and line breaks. Excel **.xlsx** workbooks are read directly, with a choice of worksheet; dates, times, booleans and numbers come through as in Excel. You can skip leading rows and say whether the first row holds column names. A live preview shows the first 100 rows.
  - **Target:** a **new table**, with column names from the header and guessed types (`INT`/`BIGINT`, `DECIMAL(p,s)`, `DATE`/`DATETIME`, `TINYINT(1)`, `VARCHAR(n)`/`TEXT`; codes with leading zeros stay text), all editable, plus an optional auto-increment id. Or an **existing table**, with file columns matched to table columns by name (ignoring case, spaces, underscores and accents) and adjustable.
  - **Options:** what to do with existing keys (report as errors, skip, update, or replace), empty cells and a NULL marker (`\N`), decimal comma (`1 234,56`), day-first or month-first dates (both suggested from the data), stop at the first error or skip failing rows, all-or-nothing in one transaction, and emptying the table first. The SQL that will run is previewed.
  - **Import:** batched multi-row INSERTs with a progress bar, remaining time and a Stop button. Failing rows are reported with their row number in the file and MySQL's message; warnings are counted and sampled. Read-only sessions can't import, and production sessions ask first.
- **Test data generator** (right-click a table in the tree or in the Data tab › Generate test data…): fills a table with realistic made-up rows.
  - **Generators:** each column gets one picked from its name and type, which you can change: names, e-mail addresses, phone numbers, addresses, cities, countries, companies, URLs, IP addresses, words, sentences and paragraphs, numbers and decimals in a range, dates and times in a range, yes/no, UUIDs, random bytes, enum and SET values, small JSON objects, points, a constant, a sequence, or NULL. AUTO_INCREMENT, generated columns and columns with a `CURRENT_TIMESTAMP` default are left to the server.
  - **Keys:** foreign keys pick existing parent rows (up to 5,000 sampled; all columns of a composite key from the same parent). Integer keys without AUTO_INCREMENT continue after the current maximum. Values in single-column unique keys get a running suffix, so they don't collide.
  - **Options:** the number of rows (up to 1,000,000) and the share of NULLs in nullable columns. Values are cut to the column's length. **Preview** shows a sample first.
  - **Insert:** batched multi-row INSERTs (500 rows each) with progress and Stop. The production confirmation applies. **Open SQL in query tab** (up to 5,000 rows) lets you review the statements first. Not available on read-only sessions.
- **Dark mode:** a light and a dark theme, plus "Follow system", which switches live when the OS theme changes. Toggle with the sun/moon toolbar button or pick in **Tools › Theme**. The saved theme is applied before the window first paints (no light flash), and the app window's title bar follows it.
- **Updates** (Help › Check for updates…): ZawSQL checks GitHub for a newer release once a day (switch it off in Preferences) and shows "ZawSQL x.y is available" in the status bar. The dialog shows the release notes and offers **Download and install**, **Skip this version** or the release page.
  - The download is checked against the release's published SHA-256 checksum. If it doesn't match, it is discarded and nothing changes. On Windows, a signed copy of ZawSQL also requires the update to carry a valid signature from the same publisher; About shows who signed your copy.
  - **Restart now** saves your tabs, swaps the executable (the previous one is kept with an `.old` suffix until the new version has started) and starts the new version. It takes over the same port, so the open window reloads into it; open connections are closed (it asks first).
  - Updating needs a standalone build in a folder you can write to. When running from source, or from a read-only location such as `Program Files`, the dialog says so and links to the download page instead.
  - **What's new:** the first time a newer version starts, whether the updater installed it or you replaced the file by hand, ZawSQL shows the release notes of every release since the version you ran before, newest first. It shows them once; a fresh installation shows nothing. The updater saves the new version's notes before restarting, so they appear even without a connection to GitHub. Help › What's new… shows the current version's notes again, and Preferences can switch the automatic dialog off.
- SQL log panel and status bar. Every log line has a timestamp with milliseconds (2026-10-05 14:03:21.457), taken on the server as each statement is sent, so the gaps show how long statements took. Right-click the log to hide or show the timestamps; Copy includes them while they are shown.
  - **Slow statement markers:** the server also measures how long each statement took, from sending it until its results were read. Hover over a statement in the log to see it. Statements slower than a threshold (1 s by default) get a highlighted line with their duration next to them, and ten times over the threshold shows in red. Right-click the log › Mark slow statements to pick the threshold (100 ms to 30 s) or switch the markers off, also in Preferences; Next slow statement steps through them. Copy adds `/* took 2.35 s */` to slow lines.
  - **Line actions:** right-click a statement in the log to open it in a new query tab, EXPLAIN it on the session and database it ran in (for SELECT, UPDATE, DELETE, INSERT, REPLACE, WITH and TABLE), copy it, or show only that session's lines.
  - **Find and filter** (Ctrl+F in the log, or right-click › Find…): a find bar over the log shows only the lines containing the text (ignoring case). **Errors** shows errors with the statements that caused them, **Slow** only statements marked as slow, and with several sessions in the log a list picks one. It counts the lines shown ("3 of 230 lines"); Esc closes it and shows everything again.
  - **Save** (Ctrl+S in the log, the bar's save button, or right-click › Save log…): the shown lines as a `.sql` file that can be run again. Statements end with `;`, and times, durations and session names are comments.

## Screenshots

**Session manager**: saved connections with SSL, compression and read-only options.

![Session manager dialog with connection settings](docs/connection-window.webp)

**Session import**: sessions found in DBeaver, with their SSH tunnels, production and read-only flags; one already saved and a PostgreSQL connection skipped.

![Import sessions dialog listing DBeaver connections](docs/session-import.png)


**Data tab**: editable grid with typed coloring, key icons, paging, filters and a context menu for editing, quick filters and export.

![Data grid with context menu](docs/data-grid.webp)

**Table editor**: columns, indexes, foreign keys, partitions, plus live CREATE and ALTER code.

![Table structure editor](docs/table-editor.webp)

**User manager**: accounts, passwords, limits, privileges and roles.

![User manager dialog](docs/user-manager.webp)

**Saved queries and snippets**: the library panel in a query tab, with folders, a filter and a tab linked to a saved query.

![Query tab with the saved queries panel grouped by folder](docs/saved-queries.png)

**CSV / Excel import**: encoding and delimiter detection with a live preview, then the target table, column mapping and options.

![Import wizard previewing a semicolon-separated CSV file](docs/import-wizard.png)

**Visual EXPLAIN**: what to look at first, and the plan as a diagram with access types, indexes, rows and cost shares.

![Visual EXPLAIN of a join with a dependent subquery](docs/explain.png)

**Server monitor**: live load charts with a hover tooltip, headline tiles and a table view.

![Server monitor with query, connection, network and row-operation charts](docs/server-monitor.png)

**Locks & transactions**: who blocks whom, a metadata lock wait behind an idle transaction, open transactions and the latest deadlock.

![Performance panel showing a row lock wait, a metadata lock wait, open transactions and the latest deadlock](docs/locks.png)

**Server health report**: the verdict, the problems to fix first, and each finding with what it means and the SQL to fix it.

![Server health report listing an account without a password, a table without a primary key and other findings](docs/health-report.png)

**Replication**: a replica stopped by a conflicting row, with the worker's error, the failed transaction, positions and GTID sets.

![Replication status of a replica stopped by a duplicate-key error](docs/replication.png)

## Requirements

- To build: [Docker](https://docs.docker.com/get-docker/) (the Rust compiler runs in a container), or a [Rust toolchain](https://rustup.rs)
- To run a published build: nothing on Windows 10 and 11 (self-contained; the WebView2 runtime comes with Windows) or macOS. On Linux the native window needs WebKitGTK 4.1 and libnotify (`sudo apt install libwebkit2gtk-4.1-0 libnotify4` on Debian and Ubuntu); without them a Chromium-based browser is used for the window (Chrome, Edge, Chromium, Brave), or the default browser.

## Run from source

```sh
cd src/ZawSQL
cargo run
```

## Build standalone executables

```sh
./publish.sh                 # Linux/macOS shell
./publish.ps1                # PowerShell
./publish.sh linux-x64       # just one platform
```

Output goes to `dist/<runtime>/`, one self-contained file per platform. The scripts run the compiler in a Docker container (`docker/Dockerfile`), so nothing but Docker is needed and any machine can build all five platforms. Building the Windows version downloads Microsoft's C runtime and Windows SDK, whose license you accept by doing so. `NATIVE=1 ./publish.sh <runtime>` uses the Rust toolchain of the machine instead; that is what CI does. On Windows, `run.bat` builds and starts the app.

> **Windows note:** Smart App Control / application-control policies may block a self-built, unsigned `ZawSQL.exe`. The release builds are signed (see [Code signing](#code-signing-windows)). For your own builds, sign the executable.

### App icon

The icon (a database carrying the Z of ZawCloud, on the ZawCloud gradient tile) lives in `assets/icon`: `zawsql.svg` for 48 px and up, `zawsql-small.svg` for 32 px and below. `build-icons.mjs` renders them into PNGs (`assets/icon/png`, 16–512 px, for Linux and macOS packaging) and `src/ZawSQL/zawsql.ico` (16–256 px), which is embedded into `ZawSQL.exe`. After changing an SVG:

```sh
cd tests/e2e && npm ci && npx playwright install chromium
node ../../assets/icon/build-icons.mjs
cp ../../assets/icon/zawsql-small.svg ../../src/ZawSQL/wwwroot/favicon.svg
cp ../../assets/icon/zawsql.svg ../../src/ZawSQL/wwwroot/logo.svg
cp ../../assets/icon/png/zawsql-256.png ../../src/ZawSQL/wwwroot/icon-256.png
```

## Testing

| Suite | What it covers | Command |
| --- | --- | --- |
| Unit tests | read-only guard, SQL log timing, `SHOW GRANTS` parser, value formatting and quoting, encrypted session store, library file and backup, HTTP layer (token, static files, sessions, state, library), update checks (version comparison, checksum verification, publisher rule, Authenticode on Windows, executable swap, a fake release feed, release notes since a version), health report account parsing, manual-commit transactions (statement effects on the open transaction), session import (HeidiSQL settings and password decoding, DBeaver data sources and encrypted credentials, Workbench connections.xml, read → pick → save without passwords reaching the page), CSV/.xlsx reading, encoding and delimiter detection, type guessing, value conversion | `cargo test` |
| Integration tests (`tests/api`) | browsing, statement durations in the SQL log, partitions and subpartitions as the servers report them, data formatting, row edits, queries and cancel, dump plus re-import, read-only enforcement, user manager, partitions, table maintenance, server monitor sampling, session flags, SSH tunnels (password, keys, host key checks), CSV/Excel import (new and existing tables, duplicate-key modes, row-numbered errors, all-or-nothing rollback), slow query and lock insight (digests, row and metadata lock waits, deadlocks, slow log table), Visual EXPLAIN (JSON plan, tabular EXPLAIN, ANALYZE, read-only rules), replication status (live replica: threads, lag, GTIDs, stop/start, a replication error and its recovery), manual-commit tabs (isolation from other connections, commit, rollback, implicit commits, grid edits in the transaction, a lost connection, a closed window freeing its locks), running on several servers (connected and temporarily connected sessions, per-server errors, a wrong or unsaved password, read-only sessions, stopping at the first error, stopping a run), health report facts (tables, indexes, auto-increment, accounts, a user without access to mysql.user) | `cargo test` with `ZAWSQL_TEST_HOST` set (see below) |
| UI unit tests | SQL splitter, SQL log filtering and export (sessions, USE tracking, what EXPLAIN accepts, errors with their statements, the .sql file), safety classifier, highlighter, cell previews (when they show, JSON indenting, long values, placement), partition and subpartition SQL (server-named and named subpartitions, appending, REORGANIZE for option changes, validation, what stays read-only), reading partition and subpartition options from SHOW CREATE TABLE (real MySQL and MariaDB output), user-manager SQL, grid export, monitor rates and axis scales, snippet expansion, library grouping and import, SQL formatter (layout, keyword case, comments, stored programs, round-trip safety), log timestamps, query parameters (finding them outside strings and comments, literals per type, binding, remembered values), import column matching and validation, query statistics snapshots and lock summaries, EXPLAIN plan parsing for MySQL and MariaDB (from real captured plans) and EXPLAIN ANALYZE trees, replication health, lag and advice, update notices and release-note rendering, when to show "What's new", manual-commit status and defaults, combining results from several servers (Server column, differing columns, summary, picker), server groups (saving, replacing, deleted sessions, matching the selection), the recent WHERE filter list (order, limits, forgetting), slow statement markers (duration format, thresholds, stepping through them), health report checks (against facts captured from MySQL and MariaDB: every check, end-of-life dates, redundant-index rules, a busy server, the saved HTML) | `cd tests/js && npm test` (Node 22+, no dependencies) |
| End-to-end | real browser: session manager, grid editing, full text of a cell on hover, query tab and in-place result editing, WHERE-less DELETE guard, SQL log timestamps (format, hiding them), slow statement markers (threshold, duration, hover, next, off), SQL log line actions (EXPLAIN on the right session, open in a tab) and find bar (text, errors, saving the shown lines), recent WHERE filters (remembered after they run, picked by mouse and keyboard), query parameters (types, validation, preview, remembered values), manual commit (rollback, commit, running right after switching, ending a transaction), running on several servers (picker, confirmation, combined result and summary), server groups (save, select, run from the toolbar and the Query menu, delete), saved queries and snippets, SQL formatter, Visual EXPLAIN, table editor, partition editor (adding, naming and checking subpartitions, subpartition options through the dialog), table maintenance, server monitor (charts, tooltips, table view), replication status, server health report (findings, filters, fix in a query tab, saved HTML), session import from a HeidiSQL export and connecting with it, user manager, dark mode, performance panel (top queries, killing a lock holder), CSV import wizard, SSH tunnel, no JS errors | `cd tests/e2e && npm ci && npx playwright install chromium && npx playwright test` |

Integration and end-to-end tests need a MySQL or MariaDB server, configured with environment variables. The account needs full privileges; tests create and drop their own uniquely named databases and users.

```sh
docker run -d --name zawsql-test -e MYSQL_ROOT_PASSWORD=secret -p 3306:3306 mysql:8.4
export ZAWSQL_TEST_HOST=127.0.0.1 ZAWSQL_TEST_PORT=3306 ZAWSQL_TEST_USER=root ZAWSQL_TEST_PASSWORD=secret
cargo test
```

Without `ZAWSQL_TEST_HOST`, the integration tests do nothing. The SSH tunnel tests also need the throwaway SSH server from `tests/ssh` (see its README) and `ZAWSQL_TEST_SSH_*` variables. The replication tests need a replica of the test server: set `ZAWSQL_TEST_REPLICA_HOST` (and `ZAWSQL_TEST_REPLICA_PORT`) to it.

**CI** (`.github/workflows/ci.yml`) runs on every push and pull request, without starting any database containers:
- build and unit tests on Windows, Linux and macOS (the integration tests do nothing there)
- the UI unit tests on Node

The integration and Playwright tests need a MySQL or MariaDB server, so run them locally, for example against throwaway Docker containers (`docker run -d -p 3306:3306 -e MYSQL_ROOT_PASSWORD=… mysql:8.4`, likewise `mariadb:11.4`).

When everything passes on a push, it also publishes the standalone builds for all five platforms as downloadable artifacts.


## Releases and updates

Push a version tag to publish a release:

```sh
git tag v1.2.0 && git push origin v1.2.0
```

CI then builds all five platforms with that version number. It creates a GitHub release with:
- `zawsql-<runtime>[.exe]` executables
- a `SHA256SUMS` file
- generated release notes

A tag with a suffix (`v1.3.0-beta.1`) becomes a pre-release. ZawSQL's update check reads the latest release (pre-releases are ignored), downloads the executable for its own platform and refuses it unless it matches `SHA256SUMS`. The checksum guards against a broken or tampered download in transit. It is not a publisher check: on Linux and macOS, the release files are only as trustworthy as the GitHub repository they come from. On Windows, a signed ZawSQL checks the update's Authenticode signature (the same check Windows makes) and installs it only if it is signed by the same publisher, so a replaced release file is refused even with a matching checksum. Unsigned copies, such as development builds and releases made before signing was set up, rely on the checksum alone.

On Linux and macOS, make a manually downloaded executable runnable with `chmod +x zawsql-linux-x64`. The updater does this itself.

`ZAWSQL_UPDATE_URL` points the update check at a different release feed (a GitHub-style `releases/latest` JSON), for example an internal mirror; plain `http://` is then allowed too.

### Code signing (Windows)

When it is configured, the release workflow signs `zawsql-win-x64.exe` with [Azure Artifact Signing](https://learn.microsoft.com/azure/artifact-signing/) (formerly Trusted Signing). This happens before `SHA256SUMS` is written, so the checksum covers the signed file. The workflow then checks the signature and that the signed build starts. Signed builds pass Smart App Control and show the verified publisher in SmartScreen and in the file properties. Without the configuration, releases still go out, unsigned, with a warning in the workflow run.

One-time setup:

1. In the Azure portal, create an **Artifact Signing account**. Note its endpoint, which depends on the region (for example `https://weu.codesigning.azure.net/`).
2. Complete **identity validation** for your organization or yourself, then create a **certificate profile** of type *Public Trust*.
3. In Microsoft Entra ID, register an app, for example `zawsql-signing`. Under *Certificates & secrets › Federated credentials*, add a **GitHub Actions** credential with:
   - organization `radzaw`
   - repository `zawsql`
   - entity type **Environment**
   - name `release`

   No client secret is needed: GitHub signs in with OIDC.
4. On the signing account (or just the certificate profile), assign that app the **Artifact Signing Certificate Profile Signer** role.
5. In the GitHub repository, open *Settings › Environments*, create `release` and limit its deployment branches and tags to `v*`. Add to it:
   - **secrets** `AZURE_CLIENT_ID`, `AZURE_TENANT_ID` and `AZURE_SUBSCRIPTION_ID`
   - **variables** `AZURE_SIGNING_ENDPOINT`, `AZURE_SIGNING_ACCOUNT` and `AZURE_SIGNING_PROFILE` (the certificate profile name)

Only tag builds are signed. Builds from `main` and pull requests never touch the signing account.

## Command line

```
ZawSQL [options]
  --port <n>        Listen on this local port (default: random free port)
  --no-browser      Don't open a window; print the URL instead (implies --keep-alive)
  --use-browser     Use a browser app window instead of the native window
  --keep-alive      Keep running after the last browser window is closed
  --browser <path>  Chromium-based browser for the app window (implies --use-browser)
  --config <dir>    Configuration directory (saved sessions, UI state)
  --token <value>   Fixed API token instead of a random one (for automation and tests)
```

Configuration is stored in `%APPDATA%\ZawSQL` on Windows, `~/.config/ZawSQL` on Linux and `~/Library/Application Support/ZawSQL` on macOS. The native window keeps its web view data in `webview/` there, the fallback browser window its profile in `browser/`.

## Keyboard shortcuts

| Key | Action |
| --- | --- |
| F5 | Refresh |
| F9 / Ctrl+F9 / Ctrl+Shift+F9 (Ctrl+Enter) | Execute all / selection / current statement |
| Ctrl+Alt+F9 | Run on several servers |
| Ctrl+Space | Autocomplete (also opens after typing `.`) |
| Ctrl+Shift+Space | Parameter hint for the call at the caret |
| Ctrl+/ | Toggle comment |
| Ctrl+T | New query tab |
| Ctrl+Shift+E | Visual EXPLAIN of the statement at the cursor |
| Ctrl+Shift+F | Format SQL (the selection, or everything) |
| Ctrl+K | Ask Claude to write SQL |
| Ctrl+S / Ctrl+Shift+S | Save query to the library / save as a new query |
| Ctrl+F / Ctrl+S in the SQL log | Find in the log / save the shown lines as .sql |
| Tab after a snippet trigger | Expand the snippet; then Tab / Shift+Tab move between its fields, Esc finishes |
| F2, Enter or typing | Edit grid cell (Ctrl+Enter applies multi-line edits) |
| Insert / Ctrl+Delete | Insert row / delete selected rows |
| Ctrl+Shift+N | Set cell to NULL |
| Esc | Cancel edit |

## Security model

- The backend listens on `127.0.0.1` only.
- Every API call needs a random per-process token, which is passed to the app window in the URL fragment. Other local web pages can't use the backend. A browser app window (`--use-browser`, or the fallback when there is no native window) gets a one-time code on its command line instead, because other users of the machine can read command lines. The page trades the code for the token once, so a copied URL opens nothing.
- Saved passwords are encrypted with a random key in the configuration directory (file mode `0600` on Unix). This keeps them out of plain sight, but it doesn't replace OS account security.

## Architecture

```
src/
  main.rs, app.rs       start-up, HTTP server, token check, embedded static files, window launch
  options.rs            command line
  api/*.rs              the HTTP endpoints (/api/...), one file per area
  db.rs, values.rs      running SQL (text protocol), formatting values the way the UI expects
  connections.rs        per-session main connection, query-tab connections, short-lived metadata connections
  tabtx.rs              manual-commit tabs: what statements do to the open transaction
  exec.rs, multi_run.rs query tabs: running statements, on one server or several
  read_only_guard.rs    refuses statements that write in read-only sessions
  table_meta.rs         columns / indexes / foreign keys / SHOW CREATE
  row_writer.rs         grid edits -> INSERT / UPDATE / DELETE
  dumper.rs             SQL export
  importer/             CSV / .xlsx reading, type guessing, batched import jobs
  session_import.rs     sessions of HeidiSQL, DBeaver and MySQL Workbench
  server_monitor.rs     status/variables/active-queries sample for the live monitor
  insight.rs            statement digests, slow log, lock waits, transactions, deadlocks
  explainer.rs          EXPLAIN FORMAT=JSON / ANALYZE for Visual EXPLAIN
  replication.rs        replica channels and primary status, normalized across MySQL and MariaDB
  claude_cli.rs         Ask Claude: runs the installed claude program, without tools
  ssh.rs                SSH tunnels
  sessions.rs           saved sessions, UI state and the query library (JSON)
  updater.rs            update check, download, verification and swapping the executable
  heartbeat.rs          exits when the last browser window closes
  window/               the native window: wry on Windows and macOS, WebKitGTK loaded at run time on Linux
  browser.rs            fallback: finds Chrome/Edge/Chromium and opens an --app window
src/ZawSQL/wwwroot/     UI (no build step, no external dependencies)
  js/app.js             layout, menus, tabs, tree actions, autocompletion
  js/grid.js            virtualized editable grid
  js/editor.js          SQL editor (autocompletion, snippet tab stops)
  js/library.js         saved queries and snippets: format, snippet expansion, import
  js/sqlformat.js       SQL formatter (tokenizer, layout, keyword case, round-trip check)
  js/views/*.js         Host, Database, Table, Data, Query tabs and dialogs
tests/api/              integration tests of the HTTP API (unit tests are in the source files)
```

Each connected session has one **main connection**. Query tabs and grid edits run on it, so `USE`, variables, temporary tables and transactions persist as in HeidiSQL. Tree browsing and metadata use short-lived connections of their own, so they don't wait for a long-running query.

## Not (yet) implemented

SSH agent / jump-host chains, old binary Excel .xls files (save them as .xlsx or CSV).

## Credits

The native window uses [wry and tao](https://github.com/tauri-apps/wry) (Apache-2.0 or MIT) on Windows and macOS.
