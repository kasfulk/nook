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
catalog; mapping refuses `tables: ["*"]`. The wizard's Mapping section picks each file column's
target from the table's own columns, and `tools.importWizard` takes the same `columnMapping`, so
an edited mapping is validated by the dry run before anything is written. (`tools.importWizard`,
`transfer.columnMapping`)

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
The visual surface is in too: `ui.objectEditor` (Design toolbar and control channel) opens one modal
that lists the connection's triggers / routines / sequences from the catalog cache, shows a selected
object's stored definition with a typed-name drop, and creates from a form whose preview is built by
the same `nook_model::ddl` functions the engine runs. A connection whose dialect cannot hold the
object — SQLite routines and sequences, MySQL sequences, any non-SQL engine — says so in the dialog
and leaves Create disabled, because a form whose every run fails is a worse answer than a sentence.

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
`tools.exportExcel` writes one or more query results to an XLSX workbook with styled headers.
Pass `sql` for the original single sheet or `sheets` with a name and query for each sheet.
Still open: `.xls` (legacy binary) input.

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
`Executing i/n…` pill, and a live `Stop`. `pump_runner` advances the worker each frame.

Shipped: the right pane of a split tab routes its Run the same way — `sql.runAsync` with
`pane: "right"`, the same running state in its own toolbar, and its own `Stop` — so its rows stream
into `SplitState.results` while the frame keeps drawing and the left pane's results stay put.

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
catalog browse, grid edits, a command console (RESP lines on Redis, JSON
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
- Cloud and team features: shared query library, synced settings (`cloud.*`).

Shipped since this list was written — struck through rather than deleted, so the record of what was
planned stays readable:

- ~~A modelled-layout editor: move boxes by hand, save and load a model file (`diagram.manualLayout`)~~
  — the canvas drags boxes and persists each one through `diagram.manualLayout`, the tab and the SVG
  export both read the saved positions, and `diagram.modelFile` round-trips them.
- ~~Copy a view definition when synchronizing structures~~
- ~~Bi-directional and rule-based sync (`sync.bidirectional`, `sync.conflictRules`)~~
- ~~Blob editing (`grid.blobEditor`)~~
- ~~Parameterised queries from the editor (`sql.parameterised`)~~
- ~~Data profiling (`tools.dataProfiling`)~~
- ~~Localisation (`platform.i18n`)~~
- ~~SSH-by-password (`conn.sshPassword`)~~ — and the "needs the login keychain" note it carried is gone:
  macOS uses `security`, Linux `secret-tool`, and Windows has no keychain so the profile keeps the
  password.
- ~~Windows and Linux builds (`platform.windows`, `platform.linux`)~~ — CI builds, lints and tests
  both, the release workflow ships both, and `platform.windows`/`platform.linux` now report the
  runner and target behind each claim.
- ~~Export to DBF (`tools.exportDbf`)~~ — dBASE III beside the reader, every field text, over-wide
  values refused.
- ~~Print a diagram to PDF (`diagram.exportPdf`)~~ — one A4 landscape page, Latin-1 labels only.
- ~~Schema analysis (`tools.schemaAnalysis`)~~ — one pass over the cached catalog: tables without a
  primary key, foreign-key columns without a leading index, and tables with neither a key nor an
  index. A rowid `INTEGER PRIMARY KEY` is a key, not a missing index.

## 13. ~~Bind parameters on the write paths~~ — done

Every write that carries user data now binds the values server-side instead of rendering them into
the statement text: grid apply, imports (append and upsert), transfer between two connections, sync
in both directions plus the delete half, data generation and the speed probe. `nook_model::Bound`
carries a statement's placeholder SQL beside its values, and the drivers execute it through
`Driver::run_prepared` — `?` on SQLite and MySQL, `$n` on PostgreSQL, `@pN` on SQL Server, spelled by
`nook_core::placeholder`.

The seam needed two repairs before writes could ride it. PostgreSQL's bind adapter treated an empty
payload as NULL, so an empty string would have been written as NULL, and it sent `Bytes` through
`as_text()`, which replaces invalid UTF-8 — a blob is now bound in `bytea`'s own text form. Its write
path now uses `execute` rather than `query`, so `affected` is real and `grid.apply` can still refuse
an edit that matched no row.

What stays literal, on purpose: the pending-change preview, dump scripts, SQL export, dry-run
reports and the datagen script file. Those are text a human reads or replays, and each one comes from
the same internal builder as its bound twin, so the preview shows the statement that actually runs.

Measured: 2,000 single-row inserts into PostgreSQL 14 — 237 ms literal against 215 ms bound, so a
batched `VALUES` statement buys nothing at this size. Verified live against PostgreSQL 14 and MySQL
26.7. SQL Server takes the same route — `Query::execute` for a statement that returns no rows, so its
row count is real — and the battery that proves it runs in the CI `live-engines` job, which is the
only place with a server to run it against.

## Known quality ceilings, not gaps

These are deliberate and documented where they live (see `docs/architecture.md`):

- PostgreSQL *reads* stay on the simple query protocol: exact `numeric` text, no binary decoding.
  Writes bind (see §13).
- A dump, a SQL export or a saved datagen script is text and stays literal by definition.
- PostgreSQL DDL is generated from the catalog rather than asked of the server.
- The ER layout is deterministic; no physics, no auto-arrangement. Saved box positions override it
  (`diagram.manualLayout`), but nothing else moves a box.
