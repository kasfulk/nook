# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

## [0.2.0] - 2026-12-11

### Added
- The trigger / function / sequence editors have a surface: one modal behind `ui.objectEditor` and
  the Design toolbar lists what the connection already has from the catalog cache, previews the
  statement each form would run through the engine's own `ddl` functions, gives each selected object
  a definition view and a typed-name drop, and refuses dialects that cannot hold the object (SQLite
  routines and sequences, MySQL sequences, every non-SQL engine) in the dialog instead of a command
  error after the form is filled in.
- Redis and MongoDB grids write: a hash field or document cell edits inline with type coercion, a
  row inserts and deletes through the same pending list as the SQL engines, and `grid.apply` lands
  each edit as its engine's command (`HSET` through a Lua compare-and-swap, `update`/`insert`/`delete`
  filtered on `_id` plus the value the grid read). A write that matches nothing is refused with the
  reload hint rather than counted as applied; these engines have no rollback, so a mid-batch refusal
  names how many edits already landed. Opening a hash table or collection created since the connect
  now refreshes the catalog on a bind miss. Both drivers also work as transfer sources and
  `backup.dump` writes a replayable command script where it used to refuse for want of a dialect.
- Every button that leads somewhere now carries the design's leading glyph: the four button families
  (`primary_button`, `accent_button`, `ghost_button`, `dialogue_button`) take an optional mark and
  paint it in the same leading slot, so a Save reads as a floppy, Cancel as a struck-through circle
  and Test connection as a plug; `section` headings take a leading glyph too. The object tree's
  `T`/`V` monogram badges became the table and view glyphs. Symbol-only labels (`+`, `×`, `…`)
  keep their letter, and the SQL editor's toolbar stays text-only because its rows must fit the
  pane at 776px. Footer button rows in dialogs got their 8px gap back, and a mark's label now sits
  with equal padding on both sides.
- Four catalog gaps closed, 198 → 203 of 226 (89.8%): `conn.settingsFile` exports every connection
  to one JSON bundle with credential-named fields dropped and named in the answer, and imports one —
  skipping existing ids unless `overwrite` is confirmed, and validating the whole file before the
  first write. `tools.exportDbf` writes dBASE III beside the existing reader: every field is text, a
  value wider than 254 bytes is refused rather than cut, and field names are normalised to unique
  ten-byte ASCII. `platform.windows` and `platform.linux` report the build each CI runner and
  release target prove, from a static table. `diagram.exportPdf` prints the saved diagram on one A4
  landscape page through `printpdf`, shrinks a label that would overflow its box, and refuses a
  label outside Latin-1 instead of drawing it garbled; the Modeler gains an `Export PDF` button.
- Data type colours: `data.typeColors` reads, sets and resets one theme colour per data type
  class (`number`, `date`, `boolean`, `json`, `blob`), stored in `profiles.json` and read back on
  the next start. The grid paints each cell its class's colour — the declared type decides first,
  the value for a computed column — and a Preferences card edits the five classes. A grid keeps
  body text and `info` blobs until a colour is picked, and a selected cell stays body text so it
  clears the 4.5:1 floor on the selection fills. Every class colour now also clears that floor on
  the hover fill, which took a one-step darker light `ok`.
- The import wizard's Mapping section picks each file column's target from the table's own
  columns, and `tools.importWizard` takes the same `columnMapping`, so the dry run validates an
  edited mapping; a target picked after it disables Import until the dry run runs again. Renaming
  one column no longer drops the others — the wizard sends every kept column. `ui.importWizard`
  opens and runs the wizard over the control channel.
- Query builders and pinned results: `sql.findBuilder` compiles conditions, ordering and a row
  limit into one SELECT and `sql.aggregateBuilder` compiles GROUP BY columns and aggregates;
  both have a band on the query tab that inserts the compiled SQL into that tab's editor.
  `sql.pinnedResult` copies a statement's result into its own read-only tab, which a later run,
  closing the source tab, or a restart cannot discard (the tab snapshot carries the rows).
  Parity is now 197/226 (87.2%) across 242 commands.
- SQL Server driver (tiberius over TDS) with a `Dialect::SqlServer` layer: T-SQL
  DDL, `GO` batch splitting, prepared parameters, `SHOWPLAN_ALL` explain plans,
  `.sql` backup/restore, and `IDENTITY_INSERT` wrappers on dump and transfer.
- Redis and MongoDB drivers as non-SQL engines behind an `Option<Dialect>`
  driver seam: connect, catalog browsing, read-only grid, and a command console
  (RESP command lines on Redis, JSON run-command documents on MongoDB), with
  read-verb allowlists on read-only profiles. Every SQL-shaped surface refuses
  with a named `Error::Unsupported` instead of building wrong statements.
- `diagram.manualLayout` saves hand-dragged ER box positions per connection and
  schema; the diagram tab and the SVG export both read them back, and
  `diagram.modelFile` round-trips them. `diagram.erDiagram` and
  `diagram.exportSvg` now honour the saved layout instead of redrawing the
  deterministic one.
- `conn.sqlserver`, `conn.redis` and `conn.mongodb` commands; parity is now
  194/226 (85.8%) across 239 commands.
- Live batteries: env-gated `sqlserver_live`, `redis_live` and `mongo_live`
  suites plus `scripts/live-redis.sh` and `scripts/live-mongo.sh`; a new
  `live-engines` CI job runs them against containerised servers.
- Release builds now publish `checksums.txt` plus a rendered Homebrew formula (`nook.rb`) and
  Scoop manifest (`nook.json`) as release assets; see `packaging/README.md` for tap/bucket setup.

### Fixed
- Writes bind their values instead of rendering them into SQL text: grid apply, imports (append and
  upsert), the transfer, sync in both directions plus the delete half, data generation, and the speed
  probe. Values reach the server through its own parameter protocol (`?`, `$n`, `@pN`), so a
  backslash survives a server whose string rules disagree with a literal (MySQL
  `NO_BACKSLASH_ESCAPES`), a blob travels as bytes, and an empty string stays an empty string. On
  PostgreSQL the prepared seam had to learn both cases first — an empty payload had meant NULL and
  `Bytes` went through a UTF-8 lossy conversion — and the write path now uses `execute`, so the
  affected count is real and an edit that matched no row is still refused. The pending-change
  preview, dumps, exports, dry-run reports and the saved datagen script stay literal SQL.
- The light theme's `ok` token is a step darker (`#0f7a49` -> `#0d7444`) so every data type
  colour clears 4.5:1 on the grid's hover fill.

## [0.1.0] - 2026-10-28

First public release. Nook is a Navicat-style database workbench for SQLite, PostgreSQL, and MySQL, shipped as a desktop app (`nook`), a CLI (`nook-cli`), and an MCP server for agents.

- Three engine drivers (SQLite, PostgreSQL, MySQL) with SSH tunnels, SSL modes, OS keychain password storage, and read-only profiles.
- Catalog browser, data grid with inline edits and pending-changes apply, multi-statement SQL editor with completion and `EXPLAIN`/`EXPLAIN ANALYZE`.
- Design tools (tables, columns, indexes, foreign keys, views), ER diagram with SVG export, visual explain and query profiler.
- Transfer across engines, row-level sync by primary key, structure comparison with gated destructive DDL, backup/restore via `.sql`/`pg_dump`/`mysqldump`.
- Jobs with schedules and chaining, `nook-cli job serve` for cron, in-app scheduler, run log.
- MCP server over stdio (every command is a tool) and a JSON control channel for automation.
- AI chat across seven providers (OpenAI, Anthropic, DeepSeek, Kimi, GLM, Ollama, vLLM) with `@table` expansion and keychain-stored API keys.
- CLI with the full command surface: `tables`, `sql`, `dump`, `transfer`, `sync`, `backup`, `restore`, `job`, `import` (CSV/JSON/Excel), `export` (CSV/JSON/SQL/Markdown).

[Unreleased]: https://github.com/kasfulk/nook/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/kasfulk/nook/compare/942f4f9acaa11d1a4cdd8f48b6767ba97de3c17c...v0.2.0
[0.1.0]: https://github.com/kasfulk/nook/compare/f55b863e09e9a74a3964e18c465d83a5222b4e8d...942f4f9acaa11d1a4cdd8f48b6767ba97de3c17c
