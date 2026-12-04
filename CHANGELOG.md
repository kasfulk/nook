# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added
- SQL Server driver (tiberius over TDS) with a `Dialect::SqlServer` layer: T-SQL
  DDL, `GO` batch splitting, prepared parameters, `SHOWPLAN_ALL` explain plans,
  `.sql` backup/restore, and `IDENTITY_INSERT` wrappers on dump and transfer.
- Redis and MongoDB drivers as non-SQL engines behind an `Option<Dialect>`
  driver seam: connect, catalog browsing, read-only grid, and a command console
  (RESP command lines on Redis, JSON run-command documents on MongoDB), with
  read-verb allowlists on read-only profiles. Every SQL-shaped surface refuses
  with a named `Error::Unsupported` instead of building wrong statements.
- `conn.sqlserver`, `conn.redis` and `conn.mongodb` commands; parity is now
  193/225 (85.8%) across 239 commands.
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

[Unreleased]: https://github.com/kasfulk/nook/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/kasfulk/nook/compare/f55b863e09e9a74a3964e18c465d83a5222b4e8d...v0.1.0
