# ADR-0001 – One gateway owner per profile

[Architecture decisions](INDEX.md)

- **Status** Accepted
- **Recorded** 2026-12-02
- **Owners** Gateway core and the desktop gateway client

## Purpose

Let multiple clients use a profile while keeping prompt admission, active execution, and recovery under one owner.

## Overview

A desktop window can close or lose its connection while a turn or approval is active. The next client needs to find the same profile and continue without admitting the same submission twice.

## Decision

Give each running profile one gateway owner, coordinated by its exclusive profile lock. The desktop discovers or starts that process through the local control endpoint and uses profile-scoped tickets for interactive access. The gateway owns admission, execution, approval, and cancellation. The engine runs the turn and persists it through the profile's native writer. The desktop displays the returned state, and each stock messaging adapter delivers normalized input through the messaging contract.

## Consequences

### Ownership and dependencies

Desktop and bundled gateway entry points assemble the runtime. Gateway core owns profile authority. Stock adapters use the shared messaging contract, with profile ownership and assembly behind the gateway boundary.

### State, lifecycle, and operations

Closing a connection releases the client attachment. An explicit gateway stop ends the owner and saves interruption state. On restart the owner advances its persistent authority epoch, and clients use a fresh session snapshot whenever prior event replay is unavailable. Recovery keeps the original submission identity and holds uncertain work for reconciliation. The desktop shows a startup diagnostic for the failed launch stage.

### Compatibility and migration

Native clients use the supported private profile discovery and session protocols. The gateway documents the separate upstream-compatible transport subset and retains that scope through discovery. Any change to the profile identity, admission fence, or ticket scope calls for new compatibility and reconnect evidence.

## Alternatives considered

Giving each desktop window its own execution owner couples a turn to a window's lifecycle and makes retry deduplication and approvals ambiguous between clients. One global owner for every profile couples otherwise separate profile lifecycles and settings. A per-profile owner keeps discovery, failure, and recovery aligned with the profile boundary.

## Verification

- [Gateway owner tests](../../crates/gateway/tests/owner.rs) cover owner election and isolation across profiles.
- [Gateway WebSocket tests](../../crates/gateway/tests/websocket.rs) cover reconnect, retry, queueing, and crash recovery.
- [Pitlord's adapter boundary](../../tools/pitlord/README.md#rust-source-boundaries) checks imports and resolved calls into owner and assembly code.

## Related docs

- [How a chat runs](../architecture.md)
- [Local startup and recovery](../local-runtime.md)
- [Native SQLite state](0002-native-sqlite-chat-state.md)

## Notes

Review this decision if Mercury changes profile discovery scope or moves turn authority to another process.
