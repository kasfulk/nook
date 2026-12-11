# Nook roadmap

**Stage: alpha** · the core workflows are real and tested against live servers; the gaps are named.

> **Last reviewed:** 2026-12-04 · **Target:** Navicat Premium 17 (the workflow, not the code)

## Headline numbers (2026-12-05)

| Number | Value | Kind |
|---|---|---|
| Navicat feature catalog coverage | **204 / 226 (90.3%)** | measured (`cargo xtask parity` → [`docs/parity-checklist.md`](docs/parity-checklist.md)) |
| Commands | 249 registered ids | measured (`cargo xtask parity`: 45 commands beyond the catalog) |
| Engines with a live driver | **6** (SQLite, PostgreSQL, MySQL/MariaDB, SQL Server, Redis, MongoDB) | measured: catalogs, queries, edits, transfer, sync and backup run against the SQL engines; Redis and MongoDB add console, catalog browse, an editable grid (hash fields / documents), transfer-as-source and a command-script dump |
| Engines catalogued but not implemented | 1 (Oracle) | named in the catalog, no driver |
| Tests | 890 | measured (`cargo test --workspace -- --list`) |
| Code | ~84,510 lines of Rust in 7 crates, 2 apps and xtask | measured (`wc -l` over every `.rs`) |
| Surfaces over the same registry | 5 (ribbon/menus, command palette, CLI, control channel, MCP) | measured |

**Why alpha:** the eight core workflows — connect, browse, query, edit, design, transfer, sync,
back up and schedule — work end to end against real SQLite and PostgreSQL servers, and the whole
surface is reachable from a script or an agent. What is missing is breadth (more engines, more
importers, cloud and collaboration), depth in a few dialogs, and MySQL has not been exercised
against a live server on this machine (see the gaps).

## By dimension

| Dimension | Coverage | Note |
|---|---|---|
| Connections and security | 75% | SSH tunnels and SSL are in; HTTP tunnel, cloud connections and SSH-by-password are not |
| Data browsing and editing | 89% | the strongest area: paging, sort, filter, typed edits, pending SQL, transactional apply |
| Object design | 88% | tables, columns, indexes, foreign keys and views; trigger, function and sequence editors via `schema.triggerEditor`/`functionEditor`/`sequenceEditor` |
| Query work | 76% | run, format, complete, explain, history, snippets; no debugger, profiler or visual plan |
| AI query generation | 100% | 7 providers over 2 wire formats, a custom base URL each, `@table` context, keys in the keychain, the settings in the app's own SQLite store; no chat, streaming or embeddings |
| Transfer and sync | 55% | cross-engine transfer, row sync, structure diff and sync; name-based column mapping (`columnMapping`); no bi-directional sync |
| Backup and restore | 50% | SQLite scripts, `pg_dump`/`mysqldump`, restore, listing; no compression or encryption |
| Automation | 82% | jobs, schedules, run log, in-app tick and `job serve`, failure webhooks, editable chains; no remote agent |
| Monitoring | 56% | process list, status, variables, dashboard; no locks, replication or alerts |
| Privileges | 78% | users, grants, create/drop, password, grant/revoke; no audit report |
| Reports and modeler | 50% | aggregates, charts, pivot, ER diagram with saved manual layout and SVG export; no report designer, no BI dashboard |
| Import and export | 73% | CSV, JSON, `.sql`, Excel (xlsx in/out), data generation, mapping wizard; no XML or DBF |
| Platform | 33% | native app, MCP, CLI and themes; no control-channel parity in the UI checklist, no localisation; Windows and Linux binaries ship in the releases, unsigned |

## Milestones

| Milestone | State | What it means |
|---|---|---|
| M1 Skeleton | done | layered workspace, error type, cell type, dialect quoting, DDL, edit plans, structure diff, ER layout |
| M2 Drivers | done | SQLite, PostgreSQL and MySQL: catalog introspection, typed results, server info, monitor, privileges, DDL, table rebuild; SQL Server (tiberius), Redis and MongoDB: connect, catalog browse, grid edits, command console |
| M3 Engine | done | `Session`, 239 commands, the Navicat catalog, parity measurement, jobs, data generation, reports, profiles, keychain, SSH tunnel |
| M4 Surfaces | done | desktop app, CLI, MCP server, JSON control channel |
| M5 Verification | in progress | 834 tests; live runs against SQLite, PostgreSQL, MySQL 8.4 (portable server; the Homebrew binary is ICU-broken and was left alone), and Redis/MongoDB scratch servers; SQL Server's live battery awaits its first CI run |
| M6 Breadth | done | SQL Server, Redis and MongoDB drivers (gaps.md §9), live batteries, CI `live-engines` job |

## Progress log

| Date | Change |
|---|---|---|
| 2026-12-05 | `tools.schemaAnalysis` (gaps.md §12): one pass over the cached catalog — no new queries — reports tables without a primary key, foreign-key columns without a leading index, and tables with neither a key nor an index. A rowid `INTEGER PRIMARY KEY` counts as a key, not as a missing index. Parity 204/226 (90.3%), 249 commands, 893 tests. |
| 2026-12-04 | Writes bind their values (gaps.md §13): grid apply, imports (append and upsert), the transfer, sync in both directions plus the delete half, data generation and the speed probe carry a statement's placeholders beside its values (`nook_model::Bound`) into `Driver::run_prepared`. PostgreSQL's bind adapter learned that an empty string is not NULL and sends `Bytes` in bytea's own text form; its write path now uses `execute`, so `affected` is real and an edit matching no row is still refused. Previews, dumps, exports and the saved datagen script stay literal SQL, built from the same internal statement walker. Measured on 2,000 single-row inserts into PostgreSQL 14: 237 ms literal, 215 ms bound. 890 tests, 248 commands, 203/226 (89.8%). |
| 2026-12-03 | Quick wins (gaps.md §12): `conn.settingsFile` exports connections to one JSON bundle with credential-named fields dropped and named, and imports one — all-or-nothing validation, `overwrite` behind `confirm`; `tools.exportDbf` writes dBASE III beside the reader (all fields text, over-wide values refused, unique ten-byte names); `platform.windows`/`platform.linux` report the CI runner and release target each is built and tested on; `diagram.exportPdf` prints the saved diagram on one A4 landscape page, shrinks a label that would overflow, and refuses non-Latin-1 labels — with an `Export PDF` button beside `Export SVG`. 203/226 (89.8%), 248 commands, 866 tests. |
| 2026-12-03 | Data type colours (gaps.md §12). `data.typeColors` reads, sets and resets one theme token per data type class — number, date, boolean, json, blob — and the grid paints each cell in its class's colour — a user can set numbers to `accent`, dates to `ok`, booleans to `warn` and JSON to `error`. The class comes from the declared type first (SQLite reports a `boolean` or a `date` as an integer or text) and from the value for a computed column. Blobs keep `info` and plain columns body text by default, so a grid looks unchanged until a colour is picked; a selected cell paints in body text because the class colours do not clear 4.5:1 on `selection_strong`. Every class colour clears the floor on the hover fill too; the light `ok` token moved one step darker (4.41:1 -> 4.78:1 on `hover`) to get there. Stored in `profiles.json` under `type_colors`, read back on start, and edited from one Preferences card. 5 tests; parity 198/226 (87.6%), 243 commands. |
| 2026-12-02 | SQL Server, Redis and MongoDB drivers ship (gaps.md §9): SQL Server as a fourth full SQL dialect over tiberius, Redis and MongoDB as non-SQL drivers behind an `Option<Dialect>` driver seam, each with a command console and a read-only grid. 239 commands, 193/225 (85.8%) parity, 808 tests, ~81,167 lines. Live batteries run in CI's `live-engines` job; the SQL Server battery first passed there on 2026-12-02 (7 live tests plus the CLI battery: catalog, monitor, backup round-trip, diagram). |
| 2026-10-14 | The `ai.*` commands get a UI. A **Generate SQL** band inside the Query tab: the prompt with an `@table` mention list read from the live catalog, the provider as a segmented control plus a combo for the rest, and the base URL and API key as numbered steps beside it. Every field runs an existing command, so the band adds no engine surface. The base URL — the thing `ai.setKey` never saved — is stored with the provider, because it is an address rather than a secret. The key goes to the keychain when the field is left or when a request is about to run, never per keystroke. Preferences ▸ AI lists every provider with its address and key state. The band measures itself and scrolls past a cap, so a short window loses the editor last. `ui.setAiBand` opens it over the control channel for scripted screenshots. 5 new tests. |
| 2026-10-13 | AI settings moved out of `profiles.json` into a SQLite file the app owns (`<config dir>/nook.db`): mode `0600`, one row enforced by `CHECK (id = 1)`, read once at start-up, and never written by a start — an install that predates the file keeps working from the old blob until the first settings change moves the value across. The API key stays in the login keychain. `app.platform` reports `ai_db_file`. 9 new tests. |
| 2026-10-13 | AI query generation. New `nook-ai` crate: 7 providers over 2 wire formats (OpenAI-compatible and Anthropic), each with its own base URL, plus `ai.generate`, `ai.providers`, `ai.setKey`, `ai.clearKey` and `ai.tables` — reachable from the CLI, MCP, the control channel and the desktop app's command palette. An `@table` mention in the prompt expands into that table's columns, types, keys and indexes. Keys live in the login keychain, never in the profile file. Verified end to end against a local server: both wire formats, a base URL with and without `/v1`, a 401 and a 429 and a timeout surfaced verbatim, a hosted provider with no key refused before any request is made, Ollama and vLLM sent no `Authorization`, the drafted SQL ran against a real SQLite database, and a mention matching nothing warned without blocking the request. Transport is the system `curl` as a child process — no new dependency — with the body on stdin and the headers, key included, in a config file the app creates `0600` and deletes. Coverage 69.0% → 70.0%; the headline numbers, the crate table and the test count were re-measured (155 was stale: 331). The ribbon entry and a prompt dialog were the UI phase, since shipped on 2026-10-14. |
| 2026-10-12 | Interface rebuilt on a real design system: one token set for colour, spacing, radius and type; an app bar with grouped menus, painted tabs, a status bar with chips and a collapsible log; a hand-painted table widget (sticky header, row gutter, striping, dirty markers, inline editor) shared by the grid, query results, monitor, users and reports; every text token verified at 4.5:1 or better in both themes. Verified by driving the app over the control channel and reviewing the rendered frames. |
| 2026-10-12 | First working alpha: 6 crates, 2 apps, 140 commands, 69.0% catalog coverage, 155 tests. Live verification against SQLite and PostgreSQL 17: catalog, queries, grid edits, structure diff and apply, `pg_dump` backup and `psql` restore, cross-engine transfer and row sync. MySQL driver written and unit-tested; the local server is broken (`icu4c@74` missing), so it is unverified against a live server. |
| 2026-10-25 | MySQL catalog now introspects every database the connection can read instead of only the profile's database; system schemas (`information_schema`, `performance_schema`, `mysql`, `sys`) stay hidden unless the profile points into one, and the profile's database still sorts first so existing tabs and bare-name table resolution keep their meaning. Column widths in the data grid are draggable (6px strip on each header cell's right edge, clamped to 76–2000px) and persist per connection + table through `store::load_ui_state`/`save_ui_state`; new engine command `grid.columnWidths` validates names against the grid's columns. Cross-driver structure diff matches tables by bare name only when that name is unambiguous across the target's schemas — a regression introduced by the multi-database catalog, found and fixed with two regression tests (`cross_driver_match_survives_a_multi_schema_target`, `ambiguous_bare_name_is_not_matched_across_schemas`). |
