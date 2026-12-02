# Nook gaps

The ranked work list, most valuable first. Every entry names the catalog id it would close, so the
parity number moves when it lands.

## 1. ~~Verify MySQL against a live server~~ — done

The local Homebrew `mysqld` was unusable (8.3.0_1 links `icu4c.74`, only 78 ships — dyld abort before
start), and reinstalling it would replace the user's server, so it was left untouched. Instead a
portable `mysql-8.4.3-macos14-arm64` tarball was extracted to `/private/tmp` and run on port 3307
with its own datadir. Against it the battery ran end to end: `live-check.sh` (connection, catalog,
monitor, users, grid edits, dump via `mysqldump`, restore, diagram, chart), `transfer` (`2 rows,
0 failed`), `sync-data --apply` (`1 applied`, verified by reading the rows back), and
`diff-structure` (`0 change(s)`).

The battery surfaced two bugs, both fixed test-first: cross-driver structure diffs matched schemas by
name (SQLite `main` never equals the MySQL database name) and emitted a spurious add+drop pair; and
`SyncReport` labeled any run with zero applied statements "(dry run)", including applied syncs over
already-in-sync tables. Both carry regression tests; evidence table in
`.agile/nook/verification-2026-10-16-173802-nook.md`.

## 2. ~~Form view for one record~~ — done

Shipped: the engine command (`grid.formView`) and the UI form band, including editable fields that
go through the same `grid.editCell` / pending-changes path as the grid.

## 3. ~~Column mapping in the import wizard and the transfer~~ — done

Shipped: name mapping via `columnMapping` (`src=target` pairs) for CSV/JSON imports in
`tools.importCsv`/`tools.importJson` and for `transfer.data`, validated against the destination
catalog; mapping refuses `tables: ["*"]`. Still open: the import wizard UI does not surface a
mapping editor — it is parameter-level today. (`tools.importWizard`, `transfer.columnMapping`)

## 4. ~~Trigger, function and sequence editors~~ — done

Shipped: `schema.triggerEditor` / `schema.functionEditor` / `schema.sequenceEditor`, each with
`action` list/create/drop. Lists read the catalog cache; create builds the `CREATE TRIGGER` /
routine / `CREATE SEQUENCE` per dialect and runs it as one verbatim statement (so trigger and
routine bodies containing `;` survive), then refreshes the catalog. Drop asks for `confirm:true`.
PG `DROP TRIGGER` gets the unqualified name plus `ON <qualified table>`. Guarded at the command
level: routines refuse on SQLite, sequences only exist on PostgreSQL. Catalog introspection fills
triggers/routines/sequences for PostgreSQL (`pg_trigger`/`pg_proc`/`pg_sequences`) and triggers/
routines for MySQL (`information_schema`); MySQL routine DDL stays empty rather than one `SHOW
CREATE` round trip per object. The design toolbar gains `+ Trigger` / `+ Function` / `+ Sequence`.
Still open: a visual editor surface — the commands are parameter-level today, like the rest of the
command palette.

## 5. ~~Job notifications and chaining~~ — done

Shipped: `job.notifications` lists, sets and clears a failure webhook (the job's JSON status
POSTed via the system curl — email is a webhook to a mail relay), and chains are editable after
creation via `job.chain` (list or set `then`, validated acyclic, empty array clears; `job.create`
accepts the same field). A chained failure stops the chain, a due chained child never runs twice
in one tick, a referenced job cannot be deleted, and a hand-edited cycle is stopped at run time.
Still open: `job.agent`, deploying jobs to another machine.

## 6. ~~Excel import and export~~ — done

Shipped: `tools.importExcel` reads the first sheet of an `.xlsx` (calamine) through the same
`load_rows` path as CSV — `columnMapping`, `create_table` and `max_rows` behave identically — and
`tools.exportExcel` writes a query result as a plain one-sheet workbook. Still open: styles,
multi-sheet output and `.xls` (legacy binary) input.

## 7. ~~Cancelling a running statement, and painting it~~ — done

Shipped: `sql.runAsync` starts a run on a worker and reports pages as they land; `sql.stop` /
`sql.cancel` cancel it. The worker dials its own connection and records the backend pid, so a cancel
dials a sibling connection from the same profile and issues `pg_cancel_backend` (Postgres) or
`KILL QUERY` (MySQL). SQLite has no server-side cancel: it stops between pages and the command's
answer says exactly that. A cancelled run's state is `cancelled`, never `failed`.

Shipped: every run from the editor goes through `sql.runAsync` — the worker dials once and streams
the script's statements in order, reporting `i/n` on the pill, recording one `StatementRun` and one
history row per statement, and refreshing the catalog when a statement may change the shape — and the
editor paints the running state the design specifies while it is in flight: a `.prog` hairline, an
`Executing i/n…` pill, and a live `Stop`. `pump_runner` advances the worker each frame. Still open:
the right pane's own Run stays blocking, because `show_pane` takes `SplitState` out of the tab for
the paint; it needs its own register before it can stream.

## 8. ~~Visual explain plans and a profiler~~ — done

Shipped: `sql.explainVisual` normalises each engine's own plan into a tree (`FORMAT JSON` on Postgres
and MySQL, `(id, parent, detail)` rows on SQLite), flags the most expensive node, and refuses
`analyze` on a statement that would write. The register's third view draws it. `sql.profiler` runs a
read `n` times (capped at 50), reports min/median/max and the spread, and refuses a write before it
runs. `monitor.locks` and `monitor.replication` read each server's own views and refuse on SQLite
instead of returning an empty table that reads as "nothing is blocked". `monitor.alerts` evaluates
rules against `monitor.status` metrics and refuses a metric name it does not have.

## 9. ~~More engines~~ — done

SQL Server, Redis and MongoDB shipped. SQL Server is a fourth full SQL dialect +
driver (tiberius over TDS, `Dialect::SqlServer`, T-SQL DDL, `GO` batch splitting,
`SHOWPLAN_ALL` explain, `IDENTITY_INSERT` wrappers on dump and transfer). Redis
and MongoDB are non-SQL drivers (`Driver::dialect()` is `Option`): connect,
catalog browse, read-only grid and a command console (RESP lines on Redis, JSON
run-command documents on MongoDB), monitor + ACL listing on Redis; every
SQL-shaped surface refuses with a named `Error::Unsupported`. Parity covers
`conn.sqlserver`, `conn.redis` and `conn.mongodb` (193/225, 85.8%). Live batteries:
Redis and MongoDB ran locally (`scripts/live-redis.sh`, `scripts/live-mongo.sh`
against scratch servers); the SQL Server battery has not been run locally — the
CI `live-engines` job is its first live run, and the env-gated
`sqlserver_live`/`redis_live`/`mongo_live` suites run there too. Oracle remains catalogued
but unimplemented.

## 10. ~~Report designer and BI dashboard~~ — done

`report.designer` saves a report with its chart kind, sql, label and tile layout; `report.biDashboard`
lays several out on one board and `report.export` writes the board as one self-contained html file.

## 11. ~~Compressed and encrypted backups~~ — done

`backup.compression` pipes the dump through gzip; `backup.encryption` through age. `backup.local` copies
the finished file to a second location and prunes older copies.

## 12. Smaller, sharper items

Still open:

- An HTTP tunnel for locked-down networks (`conn.httpTunnel`).
- Windows and Linux builds (`platform.windows`, `platform.linux`). The keychain work in phase 9 gives
  Linux a `secret-tool` backend, but no build is produced or tested for either platform.
- A modelled-layout editor: move boxes by hand, save and load a model file (`diagram.manualLayout`).
  Loading a model exists (`diagram.modelFile`); dragging boxes does not.
- Cloud and team features: shared query library, synced settings (`cloud.*`).

Shipped since this list was written — struck through rather than deleted, so the record of what was
planned stays readable:

- ~~Copy a view definition when synchronizing structures~~
- ~~Bi-directional and rule-based sync (`sync.bidirectional`, `sync.conflictRules`)~~
- ~~Blob editing (`grid.blobEditor`)~~
- ~~Parameterised queries from the editor (`sql.parameterised`)~~
- ~~Data profiling (`tools.dataProfiling`)~~
- ~~Localisation (`platform.i18n`)~~
- ~~SSH-by-password (`conn.sshPassword`)~~ — and the "needs the login keychain" note it carried is gone:
  macOS uses `security`, Linux `secret-tool`, and Windows has no keychain so the profile keeps the
  password.

## Known quality ceilings, not gaps

These are deliberate and documented where they live (see `docs/architecture.md`):

- PostgreSQL uses the simple query protocol: exact `numeric` text, no bind parameters yet.
- Edits, imports, transfers and dumps build client-side literals through `sql_literal`.
- PostgreSQL DDL is generated from the catalog rather than asked of the server.
- The ER layout is deterministic; there is no physics or manual arrangement.
