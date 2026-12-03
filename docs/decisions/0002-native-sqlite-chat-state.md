# ADR-0002 – Native SQLite owns committed chat state

[Architecture decisions](INDEX.md)

- **Status** Accepted
- **Recorded** 2026-12-02
- **Owners** Engine conversation writer, gateway admission, and native session library

## Purpose

Keep each durable turn and its admission receipt consistent through retry, crash recovery, and migration.

## Overview

Committing a transcript independently from its gateway receipt can leave a restart with two different accounts of the same turn. The session catalog also needs to remain available while a conversation is active.

## Decision

Use the profile's `mercury.db` as the authority for committed native chat history, gateway receipts, and catalog rows. The engine owns conversation writes under its exclusive conversation lock. The gateway owns admission state and commits it with the corresponding conversation data. The library owns catalog changes under a brief catalog lock. Desktop views and gateway event replay are projections of those owners. Attachments, drafts, and other file-backed settings have their own paths.

## Consequences

### Ownership and dependencies

Engine and storage are foundational crates. The gateway composes them and the desktop acts through the appropriate catalog or runtime owner. The native writer establishes the atomic boundary for changes to a turn and its receipt.

### State, lifecycle, and operations

SQLite uses WAL with full syncing. A native backup uses the library's backup policy. A busy conversation reports `session_busy`. If a recovered receipt has an unproven outcome, the owner retains it as `unknown` until a client reconciles it and supplies the correct generation.

### Compatibility and migration

Legacy native files remain authoritative until their owning operation migrates them. The process writes native data, verifies the conversation where applicable, and archives the legacy files under `*.before-sqlite`. After migration the native database becomes authoritative for that data. Upstream Hermes imports create independent native copies. Older Mercury builds that only read JSON cannot see migrated native data.

## Alternatives considered

Separate transcript and receipt files would require another reconciliation mechanism to provide the same commit guarantee. Writing to upstream Hermes storage would couple native mutation and recovery to a format owned by a different runtime. A native SQLite authority preserves the joint commit and leaves upstream history available for import.

## Verification

- [Engine writer](../../crates/engine/src/history.rs) and [library tests](../../crates/library/src/tests.rs) cover migration and persisted state.
- [Gateway crash checkpoint test](../../crates/gateway/tests/websocket.rs) covers uncertain completion, the generation fence, retained attachments, and the held queue.
- [Native backup](../../crates/library/src/native_backup.rs) protects export and restore with its own tests.

## Related docs

- [Storage and concurrency](../../crates/library/README.md#storage-and-concurrency)
- [Gateway persistence and recovery](../../crates/gateway/README.md#persistence-and-limits)
- [Profile gateway ownership](0001-one-gateway-owner-per-profile.md)

## Notes

Review schema, backup, and restart evidence together when changing the mutation boundary or the migration's source of truth.
