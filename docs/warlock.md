# Warlock on Mercury

[Mercury documentation](INDEX.md)

## Purpose

Use Warlock to search declarations, trace graph effects, and review repository policy from a Mercury chat.

## Overview

The optional `warlock` build feature links 58 Rust operations. Warlock runs at the gateway in a native interactive chat with file tools enabled. It uses the selected checkout and the current profile's approval dialog.

## Set up a profile

Build the desktop with `cargo build --locked -p hermes-desktop --features warlock` or the gateway with `cargo build --locked -p hermes-gateway --features warlock`. Extract the matching Warlock v0.3.2 bundle for the gateway's OS and architecture. Keep the bundle layout so Lexicon can locate adapter runtimes. [Warlock release](https://github.com/Lokee86/warlock-toolchain/releases/tag/v0.3.2)

In **Capabilities → Tools**, enable Warlock and save the bundle directory. A headless operator sets the same values in the gateway profile's `agent-settings.json`.

```json
{
  "warlock": {
    "enabled": true,
    "bundle": "/absolute/path/to/warlock-bundle"
  }
}
```

Open the checkout root or an authorized Git worktree. From the chat, use `/warlock help` for the manual, or ask the agent to call `warlock_status` and `warlock_lexicon_doctor`. The agent can discover the five bundled skills through `skills_list` and open them with `skill_view` or `warlock_help`.

## Run a refactor review

Approve initialization for the active checkout. Keep the reported starting graph snapshot and resolve affected symbols and paths. After editing, approve an incremental scan and compare the two graph snapshots. Use Pitlord to evaluate the project policy and inspect introduced, resolved, and persistent findings. A denied or expired approval stops the effectful operation.

Use the manual in Capabilities or `/warlock help tools` to look up the tool inventory. Exports and saved reports land in the gateway profile's `warlock/artifacts` directory. The optional `consumer_presets` and `embedding_endpoint` fields select operator-managed consumer definitions and an embedding service for those workflows.

## Related docs

- [Capability and approval verification](verification.md)
- [Gateway commands](../crates/gateway/README.md#native-slash-commands)

## Notes

The standalone Warlock MCP transport is a separate integration. This build registers the native tools through the Warlock profile setting.
