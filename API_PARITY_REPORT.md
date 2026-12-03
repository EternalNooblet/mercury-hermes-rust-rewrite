# Hermes gateway and storage parity report

The method inventory compares Mercury's scoped roster and Teams with the pinned stock Hermes Agent v0.23.5 contract. The historical storage and profile comparison below uses Mercury `1ac307f5427405a6ae571f188d6a7ea5c6bec4d0` and upstream `caafe5389ae585ef77387a962aee05b1bcf17029`. [Full method inventory](FEATURE_PARITY.md#gateway-contract-inventory) · [Pinned stock OpenRPC contract](https://github.com/NousResearch/hermes-agent/blob/a428f5344f777ccafe389c79d5b09384abef1437/apps/shared/src/gateway-contract.openrpc.json)

## Advertised methods

Mercury declares **120** static methods in its gateway, profile, Teams, and roster dispatch tables. It also advertises methods from registered stock adapters. Request schemas, transport requirements, and effect authorization govern use of each method. [Gateway discovery](crates/gateway/src/lib.rs) · [Mercury operation catalog](crates/gateway/src/teams/actions.rs)

| Stock list | Stock names | Advertised by Mercury | Absent |
| --- | ---: | ---: | ---: |
| `methods` | 265 | 65 | 200 |
| `x-canonical-methods` | 54 | 20 | 34 |
| Either list | 294 | 73 | 221 |

`rpc.discover` filters scoped members' results. The gateway resolves the actual session, project, bot registration, or group ID at its effect boundary. Profile methods and the Teams roster require the native protocol. Global host operations retain their private local checks. Scoped team members cannot use the gateway provider settings methods. [Gateway API](crates/gateway/README.md) · [Teams authorization](crates/gateway/src/teams.rs)

## Storage and profile compatibility

**Direction.** Mercury keeps its own data folder and does not write to a Hermes profile. Its chats, gateway turn records, catalog and routines are in Mercury's own SQLite database, `mercury.db`. Opening an existing Hermes profile under `HERMES_HOME` and writing the stock stores directly is an [option for later](#option-share-the-stock-stores), not a requirement. It would be off unless a user turned it on.

This comparison describes the source revisions above. Paths are relative to the selected profile unless noted. Stock resolves its home through `HERMES_HOME`. Mercury's native data directory can be set with `HERMES_RUST_DATA_DIR`. [Stock profile paths](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/hermes_constants.py) · [Mercury library root](crates/library/README.md#storage-and-concurrency)

| Data | Stock Hermes | Mercury |
| --- | --- | --- |
| Chats and runtime state | SQLite `state.db` stores sessions, message rows, stored system prompts, FTS indexes, and runtime records such as admissions and worker receipts. [SQLite schema](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/persistence/sqlite/_schema_ddl.py) | `mercury.db` holds the catalog, projects, and selection, and a row per turn and gateway receipt. At `1ac307f` these were `library.json`, `conversation.json`, and `conversation.running.json`, which [move once](crates/library/README.md#storage-and-concurrency). A chat's folder can hold `gateway.json`, `queued-prompts.json`, `draft-attachments.json`, `remote-session.json`, `hermes-source.json`, process receipts, and `attachments/`. The catalog and sessions also use file locks. [Native library](crates/library/README.md#storage-and-concurrency) · [History storage](crates/engine/src/history.rs) |
| Projects | Per-profile SQLite `projects.db` holds projects, folders, and project metadata. Stock relates sessions to project workspaces. [Stock projects database](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/hermes_cli/projects_db.py) · [Stock project routing](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/tui_gateway/methods_projects.py) | `mercury.db` holds project entries and selection alongside the chat catalog. [Native library](crates/library/README.md#storage-and-concurrency) |
| Configuration and credentials | Profile settings are in `config.yaml`, with credentials from sources such as `.env` and `auth.json`. TOML appears in integrations such as Codex's `config.toml`. [Settings](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/hermes_cli/config.py) · [Auth store](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/hermes_cli/auth.py) · [Codex integration](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/hermes_cli/codex_runtime_plugin_migration.py) | Native settings include `agent-settings.json` and desktop preferences. Provider keys are in `providers/endpoints.json` and sign-ins are in `accounts-oauth.json` and `portal-oauth.json` in the main data directory. They are sealed with a key from the system credential store where one is available, but not when `HERMES_RUST_DATA_DIR` is set. Messaging, remote gateway, and MCP credentials have their own files. Some sign-ins can be borrowed read-only from stock's `auth.json`. Copied sealed values cannot be opened on another computer. The gateway reads selected `config.yaml` settings for dashboard auth and the terminal backend. [Agent settings](crates/engine/src/settings.rs) · [Credentials at rest](crates/engine/src/secret.rs) · [Gateway auth](crates/gateway/src/auth.rs) · [Terminal backend](crates/gateway/src/shell_exec.rs) |
| Persona and memory | `SOUL.md` and workspace context contribute to the system prompt. `memories/MEMORY.md` and `memories/USER.md` store agent and user notes. [Prompt builder](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/agent/prompt_builder.py) · [Memory](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/website/docs/user-guide/features/memory.md) | The engine also reads `SOUL.md` and supports those Markdown note files. [Native prompt assembly](crates/engine/src/lib.rs) · [Native notes](crates/engine/src/memory.rs) |
| Scheduled jobs | Job definitions use `cron/jobs.json`. [Cron store](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/cron/jobs.py) | The native scheduler keeps routines and their runs in `mercury.db`. At `1ac307f` it used `cron/jobs.json` in its own format. Test schedule parsing, ownership, and next-run state before moving jobs between the two. [Native cron store](crates/engine/src/cron/store.rs) |
| Bots, groups, and plugins | Not compared here. | `bots.json`, `groups.json`, `webhooks.json`, `plugins/installed.json`, and `plugin-data/<plugin>/config.json`. [Bots and groups](crates/library/src/bots.rs) · [Plugins](crates/engine/src/plugins.rs) |

Mercury's manual history importer copies the SQLite database and any WAL into a private read-only snapshot. It imports a selected conversation as a new native chat, converts text and recorded tool turns, and retains stock IDs and source rows in `hermes-source.json`. Reimporting returns the existing native copy. Attachment bytes, provider settings, and stock prompt context each need a migration check of their own. [Import behavior](crates/library/README.md#manual-hermes-import) · [Importer](crates/library/src/import.rs)

The native backup uses a versioned JSON archive. Restore creates detached chats with new IDs and keeps settings, memory, and queued work as recovery copies. Credentials and workspace files are not in the archive. [Native backup and restore](crates/library/src/native_backup.rs)

### Option: share the stock stores

This describes what sharing one profile with stock Hermes would take. A fault in Mercury could then damage the user's Hermes data, and a stock schema change could break Mercury, so it needs its own decision and opt-in. It would mean using the stock SQLite schemas, migrations, indexes, triggers, and persistence semantics, and preserving the profile files and their precedence. Stock Hermes would have to be able to reopen the same profile after Mercury has added history.

- Move the session catalog and transcripts from `mercury.db` to `state.db`. Preserve the existing stock IDs, lineage, message identities, archive/pin state, tool results, stored prompts, attachment references, and full-text search. Use stock runtime tables and transaction rules for admissions, execution receipts, interruption, and recovery. This replaces the separate running checkpoint and queue as active sources of truth.
- Move projects and workspace selection out of `mercury.db` into `projects.db`. Preserve stock project IDs, folders, and session associations through the stock workspace rules.
- Move profile settings from `agent-settings.json` to the stock `config.yaml` keys. Reuse the stock environment and credential locations, `SOUL.md`, and `memories/` Markdown files. Match the stock `cron/jobs.json` schema and behavior. Map the remaining Mercury JSON state for stock-backed features to the corresponding stock stores.

### Checks for that option

Before converting existing Mercury profiles, back up the original files and pause active writers. Match previously imported chats to their stock origins. Preserve Mercury-added turns and divergent branches, record ID collisions and unmapped fields, and verify the result before activating the stock stores. After cutover, retire the replaced JSON files as active state.

**Acceptance.** Open a disposable populated Hermes profile in Mercury, resume an existing session, complete a turn, and reopen that same profile in stock Hermes. Stock must find the new turn under the original session ID, including through search. Check attachments, projects, effective settings, prompt files, and ownership after restart. Separately migrate a populated Mercury profile twice and interrupt a migration before completion. Confirm recovery, stable mappings, and no duplicated messages, tool effects, or scheduled jobs. [Existing SQLite fixtures](crates/library/src/tests.rs)

## Windows observations

The runtime probes used stock v0.23.3 and Mercury's Windows proof build labeled `3d770ee` in the integration plan. That checkpoint was squashed and is not in this repository's history. The probes launched stock `hermes serve` and Mercury `gateway run` on loopback with fresh isolated profiles, recorded HTTP status codes and top-level JSON fields, and sent representative JSON-RPC requests. Two paired captures produced byte-identical summaries. The probe script and its captures are not checked in, so this table cannot be reproduced from the repository. [Mercury Windows proof build](ONE-GATEWAY-HERDR-PLAN.md#windows-x64-release-verification)

| Probe | Stock Hermes | Mercury proof build |
| --- | --- | --- |
| `GET /api/health` | HTTP 200 | HTTP 404. Mercury's `GET /health` returned HTTP 200. |
| `GET /api/status` | HTTP 200 with 40 top-level fields | HTTP 200 with 9 top-level fields |
| `GET /api/config` | HTTP 200 | HTTP 404 |
| `GET /api/sessions` after creating a session | HTTP 200 with `limit`, `offset`, `sessions`, `storage`, and `total` | HTTP 200 with the same top-level fields |
| Legacy WebSocket `session.list` and `session.history` | List returned `sessions`. History returned `count` and `messages` for a new chat. | Same top-level fields for the tested cases |
| Legacy WebSocket `session.create` | `info`, `message_count`, `messages`, `session_id`, `stored_session_id` | All five stock fields plus `messages_omitted`, `open_requests`, `pending_approval`, `running`, and `turn_started_at` |
| Legacy WebSocket `profiles.list` and `mcp.servers.list` | Both returned results | Both returned `-32601` on this build. The current source serves them to native sessions and answers `4001` to a legacy WebSocket. |

The unchanged stock Python gateway client also passed the approval, disconnect, reconnect, retry, and history fixture against this Windows build. It discovered the native owner, exercised a deterministic tool turn, and recovered a four-message history. [Stock client fixture](scripts/verify_stock_gateway_client.py)

Windows Application Control blocked Rust Anything v4.1.0 and a fresh local Mercury build. These runtime results apply to the checksum-verified proof build. A runtime replay against the audited Mercury revision is pending.

## Drop-in acceptance checks

1. **Launch and connect.** Run unchanged stock clients against the Mercury package. Mercury starts its gateway with `gateway run` and has no `serve` command. Check `hermes serve` invocation, readiness and shutdown, `/api/health`, `/api/status`, and configuration routes. Compare the required response fields and errors. Exercise both private local discovery and deployed HTTPS sign-in.
2. **Open and migrate sessions.** Run the import and storage checks on populated stock profiles without changing them, and migrate existing Mercury JSON chats once. Verify history order and pagination across restart with unchanged stock client decoders. The [shared-store checks](#checks-for-that-option) apply only if that option is built.
3. **Run, approve, and recover turns.** Replay simultaneous submissions, implicit queueing, first receipts, approval after disconnect, cancellation, and restart boundaries. Verify that a retried request yields one committed outcome and the expected ordered events. [Gateway integration plan](ONE-GATEWAY-HERDR-PLAN.md#what-follows-the-first-demonstration)
4. **Exercise terminals and management APIs.** Run the existing stock browser-terminal and composer fixtures. Cover profile, project, group, MCP, plugin, and routine workflows using the stock method names and the appropriate client roles. [Browser-terminal fixture](scripts/verify_stock_browser_terminal.cjs) · [Composer fixture](scripts/verify_stock_composer_shell.py)
5. **Exercise headless callers.** Stock's opt-in OpenAI-compatible adapter serves `/v1/models`, Chat Completions, and Responses. Those routes are absent from the audited Mercury gateway router. For deployments that use this adapter, include the HTTP, SSE, response retrieval, and retry behaviors in the acceptance suite. [Stock API adapter](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/gateway/platforms/api_server.py) · [Mercury router](crates/gateway/src/lib.rs)

[Rust Anything v4.1.0](https://github.com/erkamyaman/rust-anything/releases/tag/v4.1.0) is one option for recording and replay. It is a third-party binary published on 24 November 2026. Check the archive against the release's `SHA256SUMS` and run it on an approved, isolated runner without credentials. Use it to record deterministic CLI and HTTP cases against pinned stock Hermes, replay the reference against itself, and then replay against the matching Mercury package with `app replay --build`. Use the existing stock-client fixtures for WebSocket flows, approvals, and reconnection. [Rust Anything whole-app workflow](https://github.com/erkamyaman/rust-anything/blob/v4.1.0/docs/whole-apps.md)
