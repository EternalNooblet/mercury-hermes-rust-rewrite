# Remote provider configuration plan

## Goal

A Mercury Desktop connected to a remote gateway configures that gateway's model
provider (endpoint, model and API key) through the existing authenticated
gateway connection. No shell session on the remote host, no environment-variable
edits and no manual restart after the initial gateway upgrade.

The desktop treats the remote gateway as the owner of provider configuration.
The gateway stores and applies it; the desktop is only a client.

One unavoidable prerequisite: the remote gateway must run a build containing
these RPCs once, and be restarted once. Afterwards all provider changes happen
from the desktop.

## 1. Server-side provider store

Reuse the existing `hermes_engine::credentials::EndpointStore` format on the
remote profile:

- `providers/endpoints.json` — saved endpoints and sealed API keys.
- `providers/selection.json` — `{ "endpoint_id": "...", "revision": N }`.
- Startup precedence: saved selection, then `HERMES_RUST_*` environment, then
  the unset default. `provider.list` reports the source (`profile`,
  `environment`, `unset`) and whether it is write-protected.
- Extend secret storage so a gateway profile outside the desktop app-data
  directory still seals keys (OS keychain when available, otherwise a 0600
  profile key). Keys are never returned; only `has_key`.

## 2. New gateway RPCs

Add these to `METHODS` and `rpc.discover`:

| Method | Params | Returns |
| --- | --- | --- |
| `provider.list` | `{}` | `revision`, `source`, `selected`, `current`, `endpoints[]` (`id`, `name`, `base_url`, `model`, `has_key`) |
| `provider.save` | `request_id`, `expected_revision`, `id?`, `name`, `base_url`, `model`, `api_key?` | `revision`, `endpoint` |
| `provider.probe` | `request_id`, `id?` or `base_url`/`model`/`api_key` | models, authenticated, warning (no secret echo) |
| `provider.select` | `request_id`, `expected_revision`, `id` | `revision`, `applied`, `model`, optional models |
| `provider.remove` | `request_id`, `expected_revision`, `id` | `revision` |

- `api_key` is write-only; omitting it on update keeps the saved key.
- `expected_revision` provides optimistic concurrency so two desktops cannot
  silently overwrite each other.
- Add `provider-admin-v1` to `runtime.describe.capabilities`.
- Emit `provider.changed` with `{revision, selected, model}` — never the key.

## 3. Apply without restarting the gateway

Replace `Shared.provider: Config` with a provider slot:

```rust
struct ProviderSlot {
    current: RwLock<ProviderState>, // config, endpoint id, revision, source
}
```

All existing `self.provider` reads (`model.options`, `setup.status`, session
creation, info and model defaults) go through a snapshot accessor.

`provider.select`:

1. Validate and persist the selection atomically.
2. Take the existing admission and session locks.
3. Refuse with `provider_busy` if any turn is running, queued or scheduled; do
   not kill work.
4. Update the slot and every idle `LiveSession.config` (base URL, key, default
   model).
5. Update idle sessions' `settings.model`, so the old placeholder model does not
   override the new provider.
6. Emit `provider.changed`.

New turns immediately use the new endpoint. This reuses the fencing logic
already implemented for the local `rust.configure-provider` path.

## 4. Desktop behavior

In **Settings → Models / Provider settings**, make the page route-aware:

- **Local mode:** current behavior.
- **Remote, SSH or Cloud:** fetch `provider.list` over the connected gateway.
  Add/Edit/Save/Use/Test call the RPCs. Never write a remote endpoint into the
  local store.
- The API key field shows `saved · paste to replace` when `has_key` is true.
- The provider list shows the source (`cachyos-pc.local · profile` versus
  `environment`) and warns when the remote is an old build without the
  capability.
- Saving over plain HTTP shows the same explicit warning as “Allow plain HTTP”.
- After `provider.select`, refresh the session snapshot and apply the new model
  to the current remote session using the existing `session.mutate` model path.
- Fix `sync_selected_settings`: it currently returns early for remote mode, so
  remote model and generation changes are never sent. Split it into local and
  remote branches.

## 5. Authorization and security

- **Who may write:** the local owner and the remote deployment-token identity.
  Password or OAuth user sessions get read-only `provider.list`.
- Secrets never cross the wire back to a client; redact keys from errors, logs,
  audit entries and events.
- Validate URL scheme and host, model and name lengths, and key header safety;
  reuse `Config::validate`. Add timeout, body-size and redirect limits to
  probes.
- Block link-local and metadata addresses by default; keep loopback and LAN
  endpoints allowed with a warning.
- Audit every mutation as `{time, identity, endpoint id, action, revision}` with
  no key.
- Use atomic file writes with locks, 0700/0600 permissions and no symlinks.

## 6. Tests and acceptance

Gateway tests:

- Save, update, remove and list; key preservation, redaction and permissions.
- Revision conflicts and idempotent `request_id`.
- `provider_busy` with a running or queued turn.
- Live swap: a synthetic provider server receives the next turn with the new
  base URL and key.
- Restart persistence and startup precedence.
- Capability gating; no secret in any response, event or log.

Integration:

- Start a remote-mode gateway on a real non-loopback peer, connect as the
  desktop client, add a provider via RPC, select it, run a turn, restart, and
  run another.
- Live check against `cachyos-pc.local:6969`: add an endpoint from the desktop,
  verify the remote session uses it, then verify the selection survives a remote
  restart.

Acceptance criteria:

1. From the desktop, connected to the remote with the deployment token, add an
   endpoint and click Save and Use. No terminal on the remote.
2. The gateway persists the endpoint; `provider.list` shows it and the key is
   never returned.
3. The next turn runs against the new endpoint.
4. A gateway restart preserves the selection without environment variables.
5. An active turn blocks the change with a clear error; no work is lost.
6. A password or OAuth user cannot mutate providers.
7. An older gateway falls back to read-only provider settings.
8. Tests pass and secrets are absent from logs, events and audit records.

## 7. Delivery order

1. Provider store, selection file, startup loading and `provider.list`.
2. Save, probe, select and remove, plus capability gating and atomic
   persistence.
3. Live apply, fencing, events and session model updates.
4. Desktop remote UI and the remote model-settings fix.
5. End-to-end and security tests, docs, then deploy the new gateway to
   `cachyos-pc.local` once.

Recommended defaults: the deployment token may write; environment-configured
providers are read-only in the UI; provider changes wait for active turns
instead of interrupting them.
