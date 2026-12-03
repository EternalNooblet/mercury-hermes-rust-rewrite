# Remote provider plan - KISS v1

Status: implemented 2026-12-02. Gateway side is deployed and tested; the desktop
card type-checks but cannot be linked on this host until `webkit2gtk-4.1` is
installed (see the rollout note).

## Goal

From a connected Mercury Desktop, set the remote gateway's provider Base URL,
model and API key. The gateway persists and applies them on the next turn. No
shell on the remote host, no `.env` edit, no gateway restart after the initial
build containing this feature.

## Verified starting point (2026-12-02)

- A GUI client is authenticated against the gateway on `0.0.0.0:6969` over plain
  HTTP and has created a session.
- Only the deployment token is configured as a remote credential (no Webapp
  public URL, no basic auth), so the client identity is `session-token`.
- The live session has `model: null`, so it inherits the shared provider
  placeholder (`your-model-id`).
- The running binary predates this feature; one rebuild/restart is required.

## Gateway

### 1. One mutable provider slot

Replace `Shared.provider: Config` with:

```rust
struct ProviderState {
    config: Config,
    source: ProviderSource, // Profile | Environment
}
// Shared.provider: StdMutex<ProviderState>
```

Add `Shared::provider() -> Config` and route every existing read through it
(about 28 sites). Reads stay short and synchronous.

Startup precedence:

- Remote mode (`allow_remote`): saved profile provider, then `HERMES_RUST_*`.
- Local mode: `HERMES_RUST_*` only, exactly as today. The local owner restart
  path must keep working.

### 2. Storage

Reuse `hermes_engine::credentials::EndpointStore` on `data/providers/` with a
single fixed record id `active`. It already provides atomic writes, locking and
0700/0600 permissions.

- One active provider, no list, no selection file.
- On save, `save(Some("active"), "Remote provider", &config)`.
- On startup, `config("active")` when remote mode is on.
- Note: OS-keychain sealing only applies to profiles under the app-data
  directory; on `backend/data` the key is protected by file permissions (0600),
  the same as `backend/.env`. Treat that disk as a secret.

### 3. Two REST endpoints

Use REST, not new WebSocket RPCs: the `Access` extractor already carries the
authenticated identity, so admin checks need no ticket/`Peer` plumbing.

`GET /api/provider`

```json
{"base_url":"https://api.example.com/v1","model":"model-id","has_key":true,"source":"profile"}
```

`POST /api/provider`

```json
{"base_url":"https://api.example.com/v1","model":"model-id","api_key":"optional"}
```

Rules:

- Never return or log the API key.
- Blank or omitted `api_key` keeps the saved key when `base_url` is unchanged.
- Changing `base_url` without a key is rejected `400`: never forward an old key
  to a new host.
- Validate with `Config::validate()` (HTTPS, or HTTP on loopback).
- `POST` requires `Access::provider_admin()`: local owner (`loopback`) or
  deployment token (`session-token`). Password/OAuth sessions get `403`.
  `GET` is readable by any authenticated identity.
- Audit/error responses redact the key.

### 4. Apply without restart

`POST` transaction:

1. Validate the request.
2. Refuse `409 provider_busy` if any live turn is running, any receipt is
   non-terminal, or scheduled gateway work is claimed. Do not kill work.
3. Persist the provider.
4. Swap the provider slot.
5. For every live, non-running session: replace `session.config`; update
   `settings.model` only when it is `None` or still the old default model.
   Per-session model choices are preserved.
6. Return the new status.

Running turns keep the config they captured. New and resumed turns use the new
endpoint. No gateway restart.

### 5. Gateway tests

1. Deployment token can `POST`; password session gets `403`; `GET` works for
   both.
2. Configure, restart the gateway, `GET` still returns the selection.
3. Model-only edit preserves the saved key; URL change without a key fails.
4. Busy turn returns `409` and leaves the old provider selected.
5. After configure, a new or resumed session uses the new base URL and key
   (fake provider server receives the request).
6. No response or test log contains the key.

## Desktop

### 6. One small card, no Models-page rewrite

Add a "Remote provider" card under Settings > Gateways, visible for Remote,
SSH and Cloud modes:

- Base URL, Model, API key (`saved - paste to replace` when `has_key`), Save.
- Load with `GET /api/provider`; save with `POST /api/provider`.
- Blank key means "keep the saved key".
- Show the source (`profile` / `environment`).
- Leave the local Models page and local endpoint vault untouched.
- After save, refresh the open session snapshot so its model label reflects the
  new provider. No prompt needs to be re-submitted.

The client reuses the bearer token it already uses for the gateway connection.
Plain HTTP already works in the current client build with its existing warning.

## Explicitly cut

- Multiple saved endpoints and endpoint selection.
- `provider.list/save/probe/select/remove` RPC surface.
- Revisions, `expected_revision`, idempotency keys.
- Capability flags and graceful degradation for older gateways.
- Events, audit log, provider-probe RPC.
- Desktop Models-page routing and local model catalog changes.

## Rollout

1. Land the gateway slot, storage, REST endpoints and tests.
2. Rebuild `backend/target/release/hermes-gateway`, restart `run.sh` once.
3. Land the desktop card.
4. From the client: enter a real provider, Save, open a new chat, confirm the
   turn uses it.
5. Restart the gateway and confirm the provider selection persists.

## Acceptance

- From another machine, with the deployment token, the user adds/changes the
  provider entirely in the desktop.
- The next turn uses the new endpoint with no remote shell or restart.
- The saved selection survives a gateway restart.
- The key is never returned, logged or shown after saving.
- A password/OAuth session cannot change the provider.
- An active turn blocks the change with a clear `provider_busy` error and loses
  no work.

## Implementation record

- Gateway: `crates/gateway/src/provider.rs` (slot, `EndpointStore` persistence,
  `GET/POST /api/provider`, `provider_busy`, live session update),
  `crates/gateway/src/lib.rs` (startup precedence, route, accessor),
  `crates/gateway/src/auth.rs` (`provider_admin`).
- Desktop: `crates/desktop/src/connections.rs` (Remote provider card),
  `crates/desktop/src/chat_view.rs` (refresh the open session after save).
- Tests: `crates/gateway/tests/provider.rs` (HTTP auth, persistence across
  restart, key redaction, real next turn against a fake provider), unit tests in
  `provider.rs` and `auth.rs`.
- `cargo test -p hermes-gateway`: all suites pass.
- Desktop type-check: `cargo check -p hermes-desktop` passes using a local
  pkg-config stub. A real link on this host is blocked by the missing Arch
  package `webkit2gtk-4.1` (which provides `javascriptcoregtk-4.1`);
  `sudo pacman -S --needed webkit2gtk-4.1` is required here. The client machine
  that already runs Mercury Desktop has this dependency.
