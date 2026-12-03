# Remote provider configuration plan

Status: implemented on `feature/remote-gateway-mode`. The desktop and gateway
speak the same JSON-RPC control plane.

## Goal

From a connected Mercury Desktop, set the remote gateway's provider base URL,
model and API key. The gateway persists and applies them without a shell on the
remote host, an environment edit or a gateway restart after the initial upgrade.

## Protocol

Provider control uses the authenticated gateway WebSocket, not a REST route.
Two methods are added:

| Method | Params | Result |
| --- | --- | --- |
| `provider.get` | `{}` | `{base_url, model, has_key, source}` |
| `provider.set` | `{base_url, model, api_key?}` | the same provider object |

- `api_key` is write-only. Omitting it keeps the saved key when the endpoint is
  unchanged.
- `provider.get` is readable by any authenticated connection.
- `provider.set` requires the local owner or the deployment token. Password and
  OAuth sessions receive `4403 permission_denied`.
- Active turns, queued prompts and scheduled work return
  `4001 provider_busy`; the change waits instead of interrupting work.
- Validation errors use `-32602`; internal failures use `-32603`.
- Both methods are advertised by `rpc.discover`.

The former `GET/POST /api/provider` route is removed. There is one control
surface, so the gateway and desktop cannot drift into two provider APIs.

## Authorization

The WS ticket carries whether its credential may administer providers:

- local owner tickets: admin;
- deployment-token tickets: admin;
- password/OAuth tickets: read-only.

`Peer.provider_admin` is set from the redeemed ticket and checked by
`provider.set`. This keeps the pre-RPC behavior: only loopback or the deployment
token can change the provider.

## Storage and apply

- One active provider is stored in the profile's
  `providers/endpoints.json` under the fixed id `active`, using the existing
  `EndpointStore` locking and permissions.
- Startup precedence: saved profile provider, then `HERMES_RUST_*`, then the
  default. Local-only gateways continue to use the environment exactly as before.
- `provider.set` validates the URL and model, keeps the old key only for the same
  endpoint, fences active work, persists, then updates the in-memory provider and
  every idle live session. Per-session model choices that differ from the old
  default are preserved.
- Running turns keep their captured configuration. New and resumed idle turns
  use the new provider. No gateway restart is needed.
- Keys are never returned in responses, events, snapshots or errors.

## Desktop

- The **Remote provider** card under Settings, Gateways, Remote/SSH loads and
  saves through the active `GatewayClient` connection.
- The normal Provider settings page also pushes a saved/selected local endpoint
  to the connected remote via `provider.set`, so the user does not have to
  re-enter the key in a separate card.
- A successful change refreshes the open remote chat.
- Plain HTTP keeps the existing warning: the token and provider key cross the
  network unencrypted. This is an explicit trusted-network choice.

## Tests

- Local owner `provider.get` / `provider.set` over a native ticket.
- Remote deployment-token management over a real non-loopback peer, including
  persistence across restart.
- Read-only peer is refused `provider.set` with `4403` and can still call
  `provider.get`.
- Key preservation when `api_key` is omitted; a new endpoint requires a key.
- Running, queued and stored non-terminal work returns `provider_busy`.
- The next turn reaches a fake provider with the newly saved URL, key and model.
- `rpc.discover` contains both methods; `/api/provider` is gone.
- No response or event contains the key.

## Rollout

1. Build and restart the remote gateway once with this revision.
2. Build the desktop from the same revision.
3. Add or select a provider in the desktop; the next turn uses it.
4. Restart the gateway and confirm the saved provider remains active.

The old REST build and the new desktop are not wire-compatible for provider
control; update both sides together.
