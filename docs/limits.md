# Current limits

[Mercury documentation](INDEX.md)

## Purpose

Route feature and recovery questions to the scope and evidence for the current implementation.

## Overview

Mercury ships an independent native desktop and gateway. [Feature parity](../FEATURE_PARITY.md) records the upstream version used for comparison and the verification level of its feature inventory. The [backend parity plan](../BACKEND_PARITY_PLAN.md) tracks proposed and remaining work.

## Boundaries that affect operators

- The native gateway documents its [supported methods and transport constraints](../crates/gateway/README.md#supported-operations). Treat an ambiguous interrupted admission as a reconciliation case. [Recovery guide](local-runtime.md#recover-a-chat-without-resending)
- The [library import guide](../crates/library/README.md#manual-hermes-import) explains how importing older history creates an independent native copy and lists format and size limits.
- Python plugins run in a separate embedded host with the [supported hooks and registration entry points](../README.md#python-plugins). Some plugins require upstream Python internals or a desktop contribution the native UI does not expose.
- Command Code publishes no usage or credits API, so `provider.usage` is OpenCode-Go-only and reports it as unavailable for Command Code; billing is in Command Code Studio. Zero Data Retention is on by default and fail-closed: a model with no ZDR-capable upstream returns `422 cmd_zdr_no_providers` rather than silently routing through a retaining provider. See [the Command Code guide](../README.md#command-code).

## Related docs

- [Documented gateway behavior](../crates/gateway/README.md)
- [Build and packaging](development.md)

## Notes

Consult the matching test or live acceptance evidence before applying a parity claim to a specific provider or platform.
