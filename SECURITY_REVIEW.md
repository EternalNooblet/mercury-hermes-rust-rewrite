# Security Review — mercury-hermes-rust-rewrite

- **Date:** 2026-12-12
- **Branch:** `security-review-2026-12-12` (from `main` @ `cda9167e`)
- **Repository:** `mercury-hermes-rust-rewrite` (Rust workspace, ~30 crates under `crates/`)
- **Method:** Manual area-by-area review of every trust boundary (authentication, network
  surfaces, tool execution, secrets at rest, prompt-injection surfaces, supply chain, CI),
  plus `cargo audit`, `cargo deny`, and a full-workspace `cargo check`. No subagents; all
  findings verified against source with file:line references.

## 1. Executive summary

The codebase is unusually well hardened for its stage. Across the entire review **no
Critical, High, or Medium severity findings** were identified. The dominant design pattern —
*narrow authenticated surfaces, owner-only capabilities, sealed secrets, parameterized
persistence, and client-never-claims identity* — is applied consistently.

Tooling evidence:

| Check | Result |
|---|---|
| `cargo audit` | **0 vulnerabilities**; 31 allowed warnings (24 unmaintained, 6 yanked, 1 unsound) |
| `cargo deny --locked check licenses sources` | **licenses ok, sources ok** |
| `cargo check --workspace --all-targets` | **passes** (3 dead-code/unused warnings, no errors) |
| Repo-wide secret grep (committed keys/tokens) | clean — only test fixtures and doc placeholders |

Findings summary (details in §4):

| ID | Severity | Finding |
|----|----------|---------|
| F-1 | Low | GitHub/Linear webhook schemes have no timestamp → unbounded replay window; dedup falls back to an unsigned delivery-ID header |
| F-2 | Low | SSH tunnel host keys are TOFU (`StrictHostKeyChecking=accept-new`), first-use MITM not detected |
| F-3 | Low | Gateway login rate limit is global (10/60 s), not per-IP/per-account |
| F-4 | Info | Python plugins run with the invoking account's full access (process isolation, no capability sandbox) — documented ADR-0003 posture |
| F-5 | Info | Dependency hygiene: 24 unmaintained, 6 yanked, 1 unsound (`lru` RUSTSEC-2026-0253, not reachable via the only consumer) |
| F-6 | Info | Deployment context: `backend/` run script binds `0.0.0.0` with `--allow-remote` + TLS; secrets there are correctly permissioned |
| F-7 | Info | Host-terminal `cwd` is client-supplied (owner-trust design, members excluded) |
| F-8 | Info | 3 dead-code warnings (`issue_scoped_ticket`, `prepare_stock_request`, unused `server`) — health, not security |
| F-9 | Info | Build-time git dependencies live in personal GitHub accounts, not org repos; dependency sources were outside this review's audit scope |

## 2. Scope and methodology

Trust boundaries reviewed, in the order an attacker would cross them:

1. **Network edge** — gateway bind rules, TLS requirements, WebSocket upgrade, HTTP surface.
2. **Authentication & authorization** — password hashing, login flow, OAuth (Google/Mercury),
   PKCE, tickets, refresh rotation, cookies, session grants, member vs. owner vs. remote peers.
3. **RPC surface** — `dispatch`, method allow-lists, per-operation permission mapping.
4. **Tool execution** — shell policy, process registry, file tools, terminal host, subagents,
   cron/scheduled runs, checkpoints/rollback.
5. **Web & fetch surfaces** — webhooks (6 signature schemes), `@url:` references (SSRF),
   MCP servers and MCP OAuth, status reports, provider inference clients.
6. **Data at rest** — secrets (`secret.rs`), endpoint credentials, messaging adapter
   credentials, Telegram store, chat DB (SQLite/FTS5), uploads, unix control socket.
7. **Prompt-injection surfaces** — privacy filter, reference expansion, summarization
   prompts, plugin/webhook content entering model context.
8. **Supply chain** — `Cargo.lock`, git dependency pins, vendored patches, `deny.toml`,
   CI workflows, packaging scripts, repo secret scan.

## 3. Tooling evidence

### 3.1 `cargo audit` (2026-12-12)

```
advisory-db ... vulnerabilities found: 0
warning: 31 allowed warnings found
```

Zero known vulnerabilities across all 1,187 locked packages. The 31 warnings decompose as:

- **24 unmaintained:** `chrono`, `chrono-tz`, `derivative`, `humantime`, `instant`, `paste`,
  `pin-utils`, `proc-macro-error`, `proc-macro-error2`, `rustybuzz`, `ttf-parser`,
  `unic-char-property`, `unic-char-range`, `unic-common`, `unic-emoji-char`, `unic-ucd-ident`,
  `unic-ucd-version`, `unsafe-libyaml`, `zbus_names` (×2), `zvariant` (×2),
  `zvariant_derive` (×2). All are transitive or UI-adjacent (iced/ttf stack, zbus/DBus);
  none is on a security-critical path where maintenance status changes exposure materially.
- **6 yanked:** `ecdsa 0.17.0`, `owned_ttf_parser 0.25.1`, `pin-project-lite 0.2.18`,
  `serde 1.0.229`, `serde_core 1.0.229`, `serde_derive 1.0.229` (serde re-yanked; harmless,
  but a `cargo update` would normalize these).
- **1 unsound:** `lru 0.16.4` — RUSTSEC-2026-0253, *"Potential use-after-free due to lack of
  panic safety in `LruCache::pop()`"*. Verified reachability: `lru` is a transitive dependency
  of `cryoglyph 0.1.0` only (`text_atlas.rs`), and cryoglyph calls `peek_lru()`/`pop_lru()`,
  **not** `pop()`; `pop_lru` uses `remove_last()` and does not traverse the affected code path.
  Not exploitable as consumed. Track an `lru` release that fixes `pop()` and bump when available.

### 3.2 `cargo deny --locked check licenses sources`

```
licenses ok, sources ok
```

One benign warning: `deny.toml:26` allows
`https://github.com/EpicGames/lore.git` but no locked crate matches that source criteria
(the crate moved to crates.io). No action needed; optionally drop the stale allow entry.

### 3.3 `cargo check --workspace --all-targets`

Finished cleanly in 1 m 54 s. Warnings (all dead code, see F-8):

- `hermes-gateway-core`: `issue_scoped_ticket` never used (`lib.rs:4596`)
- `hermes-gateway-core`: `prepare_stock_request` never used (`:510`)
- `hermes-desktop`: unused variable `server` in a test (`:1630`)

### 3.4 Committed-secret scan

Repo-wide grep for `api_key|token|secret|password` assignments with ≥20-char literals across
`*.rs`, `*.py`, `*.sh`, `*.yml`, `*.json`, `*.md`: only test fixtures
(`crates/desktop/src/lib.rs:2624`, `crates/gateway/src/messaging/protection_conformance.rs:10`,
`crates/plugins/reliquary/src/memory.rs:1582,1591`) — all obviously synthetic. No committed
keys. `.lexicon/repo/source` hits are a mirror of already-counted fixtures.

## 4. Findings

### F-1 (Low) — Webhook schemes without timestamps have no replay window

**Location:** `crates/library/src/webhooks.rs:583-591` (`verify_request`),
`crates/gateway/src/webhooks.rs:96-107` (delivery-ID fallback).

The timestamped schemes (Standard Webhooks/Svix, Hermes V2) verify an HMAC over
`id.timestamp.body` with a ±300 s window (`verify_standard`, `verify_v2_fields`). But the
GitHub (`x-hub-signature-256`) and Linear (`linear-signature`) schemes sign only the body and
return `Ok(None)` — no signed message ID, no timestamp. Consequences:

1. A captured request (body + signature) can be replayed **indefinitely**; the only barrier is
   the shared secret, which the replays already carry correctly.
2. Deduplication for these schemes falls back to an **unsigned** header
   (`x-github-delivery`, `x-gitlab-event-uuid`, …, `crates/gateway/src/webhooks.rs:102`).
   A replay that rewrites that header bypasses dedup and re-triggers the hook's effects.

**Impact:** duplicate side effects on webhook-driven automations; no confidentiality or
integrity loss (the HMAC still binds the body, scheme pinning prevents cross-scheme downgrade,
and `verify_request` runs before the library lock — `crates/gateway/src/webhooks.rs:39` verifies
at `now` with the hook's pinned scheme, `crates/library/src/webhooks.rs:579-604`).

**Recommendation:** for timestamp-less schemes, either (a) apply a best-effort recency check
against a cached per-hook delivery window, or (b) document the replay property in the webhook
docs. Low urgency: the attacker must already be able to re-send HTTP to the hook endpoint, and
the secret is required to mint valid signatures in the first place.

### F-2 (Low) — SSH tunnel host keys are trust-on-first-use

**Location:** `crates/desktop/src/ssh_tunnel.rs:62-68`, `crates/desktop/src/connections/mod.rs:549`.

Tunnel setup runs `ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new …`. The first
connection to a host pins whatever key it presents; a MITM on the very first connect is
accepted silently. Subsequent connections do get change-detection via `known_hosts`.

**Recommendation:** surface the presented fingerprint in the UI at first use (the desktop
already has a TOFU approval flow for gateway TLS certs — `crates/desktop/src/tls_trust.rs` —
so the pattern exists) or pin expected keys in connection config when available.

### F-3 (Low) — Login rate limit is global

**Location:** `crates/gateway/src/auth.rs:1230-1239`.

Sign-in attempts are throttled to 10 per 60 s in a single `VecDeque<Instant>` per gateway
(not per source IP or per account). Two consequences: a noisy or hostile client can exhaust
the budget and briefly lock out the legitimate owner (DoS-by-crowding); conversely, a
multi-account credential spray shares one budget, which is fine, but per-account counters
would stop targeted guessing of a single account faster.

**Recommendation:** keep the global cap as a backstop; add a per-account counter so repeated
failures against one account throttle independently of unrelated traffic.

### F-4 (Info) — Python plugin trust model

**Location:** `docs/decisions/0003-python-plugin-host-process.md`, `crates/python-host/src/main.rs`.

Each Python plugin runs in its own dedicated `hermes-python-host` process (accepted ADR,
2026-12-02): the process boundary isolates CPython lifecycle, PyO3 stays in the host crate,
and the engine talks to it over MCP/JSON-RPC on stdio. The ADR states plainly: *"Plugin code
still runs with the invoking account's access."* There is no capability sandbox — a malicious
plugin can read anything the user can, including sealed secret material if it can reach the
key store. This is a documented, deliberate posture, and plugin installation is a user action,
so the trust boundary is the install approval. No change requested; noted so reviewers don't
re-derive it. If plugin provenance widens (third-party marketplace), revisit process-level
sandboxing (e.g. seccomp/namespace restrictions on the host process).

### F-5 (Info) — Dependency hygiene backlog

See §3.1. 24 unmaintained + 6 yanked + 1 unsound crate, none with a known vulnerability.
`cargo deny` licenses/sources pass. Recommendation: schedule a `cargo update` to clear the
yanked serde family, and re-run `cargo audit` after any `lru` fix release. The `deny.toml`
stale source allow (lore) can be removed.

### F-6 (Info) — Deployment context (`backend/`, outside the repo)

The sibling `backend/` directory (not part of the git repo) holds a deployment:
`.env` (mode 0700) with a provider API key, a 64-char `HERMES_DASHBOARD_SESSION_TOKEN`
deliberately distinct from `data/gateway.token` (0600), TLS cert/key (0600 keys), and
`run.sh` (0700) launching `hermes-gateway gateway run --host 0.0.0.0 --allow-remote` with
TLS files. This matches the gateway's remote-mode contract (TLS required for non-loopback
binds plus a remote credential — `crates/gateway/src/lib.rs:206-209`). Permissions are
correct throughout. Nothing to fix; recorded because remote exposure changes the threat model
and reviewers should know this deployment exists.

### F-7 (Info) — Host-terminal `cwd` is client-supplied

**Location:** `crates/gateway/src/host.rs`, `crates/engine/src/herdr.rs` (`launch_shell`).

The terminal host accepts a `cwd` from the connecting client. This is safe by design: the
terminal surface is gated by a one-use ticket issued to the profile owner, members are
excluded, and terminal launch IDs are 32-byte `SystemRandom` values
(`crates/engine/src/herdr.rs:64-70`). A remote *member* peer cannot reach it. No change.

### F-8 (Info) — Dead code

`issue_scoped_ticket` and `prepare_stock_request` in `hermes-gateway-core` are never called,
and one test binds an unused `server` variable. Either wire them up or remove them; dead
authorization-adjacent code (`issue_scoped_ticket`) is worth a second look in case a call site
was dropped during a refactor.

### F-9 (Info) — Build-time dependencies come from personal accounts

**Location:** root `Cargo.toml:12,51`, `crates/engine/Cargo.toml:13`,
`crates/plugins/reliquary/Cargo.toml:17`, `crates/support/warlock/Cargo.toml:9`,
`vendor/reliquary-project-environment/Cargo.toml:11`.

**Follow-up (2026-12-12):** the pinned dependency sources were subsequently reviewed at
their trust boundaries — see [`SECURITY_REVIEW_DEPENDENCIES.md`](SECURITY_REVIEW_DEPENDENCIES.md).
That review found the linked surface is larger than the table below (five source repos, 43
linked crates, including transitive `Lokee86/lodestone` and the `ghostty-vt` fork in
`herdrdev/herdr-core`), verified all pins exact, and produced no Critical/High/Medium
findings. The "trusted by pin, not by review" gap noted below is now closed.

The five build-time git dependencies are hosted in personal GitHub accounts, not
organization repositories:

| Repo | Account | Provides |
|---|---|---|
| `Lokee86/Reliquary` | personal | `reliquary-governance`, `reliquary-memory`, `reliquary-archive` |
| `Lokee86/hermes-rust-rewrite` | personal | `glib` 0.18 backport (`[patch.crates-io]`) |
| `Lokee86/warlock-toolchain` | personal | `warlock-operations` |
| `herdrdev/herdr-core` | personal | `herdr-core` (`embedded-herdr` feature) |

Repository history shows `Lokee86` and `Brian Fernstrom` commit from the same email
(`otstructures@gmail.com`) — two identities of one contributor — and the documentation was
authored by several identities (Brian Fernstrom, itsflownium, Lokee86, StrikeRougeAgent), so
the "personal repos" and the project's own governance overlap heavily but are not identical
(`herdrdev` is a separate account).

Implications:

- **Pins contain the risk.** Full 40-char SHA pins plus `Cargo.lock` mean an account
  compromise or force-push after pinning cannot change existing builds. Exposure concentrates
  in *future* rev-bumps (code from a personal account entering the build without org review)
  and in cold builds (a deleted or renamed repo breaks them; cargo's git cache is the only
  fallback).
- **Audit scope.** This review covered Mercury's own code. The pinned dependency *sources*
  (Reliquary, warlock, herdr-core, the glib backport) live in cargo's git cache outside the
  repository and were not audited line-by-line here; their contents are trusted by pin, not
  by review.
- **Existing mitigations:** Reliquary is MPL-2.0 with each package carrying its exact source
  revision and NOTICE (`README.md:57`); the lint job audits git-sourced `glib` against
  crates.io advisories (`SECURITY.md:19`); backports that needed changes are vendored with
  documented rationale rather than rev-pinned.

**Recommendation:** for the four load-bearing pins, either mirror the pinned revisions to a
fork/org the project controls, or vendor them the way the Discord-voice backports already
are. At minimum, require a second review of any future rev-bump of these dependencies, and
record the cold-build dependency (GitHub reachability for five personal repos) in the
contributor docs.

## 5. Verified controls by area

### 5.1 Authentication and session management — strong

- **Password hashing:** scrypt N=2^14, r=8, p=1, 32-byte output
  (`crates/gateway/src/auth.rs:230`); stored hashes re-parse their own parameters
  (`:179-192`), so upgrades are forward-compatible.
- **Constant-time comparison:** `same_secret` used for tokens, secrets, and OIDC nonce checks.
- **Audience split:** Local vs. Remote audiences derived from peer IP + Host + Origin;
  forwarded headers (`X-Forwarded-*`) are rejected on the local surface, preventing proxy
  spoofing of loopback.
- **Login:** rate-limited (F-3), PKCE S256, open-redirect guard in `login_target`, CSP nonce,
  `Secure`/`HttpOnly`/`SameSite=Lax` cookies, refresh-token rotation, single-use tickets
  carrying their principal.
- **OAuth:** Google/Mercury provider verifies ID tokens with JWKS (RSA-PKCS1#2048–8192,
  SHA-256), checks issuer/audience/nonce/expiry with `same_secret` on the nonce
  (`crates/gateway/src/auth/mercury.rs:175-230`). MCP OAuth uses PKCE S256 + random state +
  loopback redirect + redirects disabled + sealed state file (`crates/engine/src/mcp_oauth.rs`).
- **Tokens:** 32–512 printable ASCII, 256-bit random; WebSocket upgrade takes a single
  credential source with `MAX_CONNECTIONS` and 6 MB frame/message caps.
- **Grants:** `SessionGrant` is server-issued and attenuated (Discover/Read/Submit/Control)
  with bounded, control-character-free identifiers (`crates/gateway/src/permissions.rs:5-27`).
  The client never claims its effect actor — the gateway reads it from the admitting
  credential (`crates/gateway/src/auth.rs:46-48`).
- **Dispatch:** profile binding, `allows_method` gate, member RPC authorization, and grant
  session pinning including the nested `ref.session_id`
  (`crates/gateway/src/lib.rs:1718-1740`).

### 5.2 Network surfaces — strong

- **Bind rules:** loopback-only unless `allow_remote`; every non-loopback bind requires TLS
  and a remote credential (`crates/gateway/src/lib.rs:206-209`).
- **Provider clients:** redirects disabled, explicit timeouts, optional CA bundle; no
  `danger_accept_invalid_certs` anywhere in `crates/`.
- **Desktop TLS:** user-approved TOFU leaf pins (`crates/desktop/src/tls_trust.rs`), pins
  compared per-connection (`crates/desktop/src/remote.rs:345`), token binding via SHA-256 of
  the bearer token (`remote.rs:211-214`).
- **Status reports:** launch-stamped URL consumed before plugins/children see the env
  (`crates/gateway/src/status_report/mod.rs:24`); bearer token charset-validated, marked
  sensitive, and duplicate encoded `t` parameters rejected
  (`crates/gateway/src/status_report/target.rs:40-66`).
- **Unix control socket:** 0600, peer-UID checks, no symlink following
  (`crates/gateway/src/owner/unix.rs`).

### 5.3 Webhooks — strong except F-1

HMAC-SHA256 verified with `ring::hmac::verify` (not hand-rolled), scheme pinned per route,
±300 s replay window on timestamped schemes, verify-before-lock ordering, dedup pinned to the
*signed* message ID when one exists (unsigned headers cannot bypass it), SHA-256 body binding,
inert payload references (`crates/gateway/src/webhooks.rs`, `crates/library/src/webhooks.rs`).

### 5.4 Tool execution — strong

- **Shell:** `bash --noprofile --norc -c` single-argument invocation; environment cleared then
  rebuilt from an allowlist of managed prefixes/names so ambient secrets (`GH_TOKEN`,
  `AWS_*`, provider keys, `BASH_ENV`/`BASHOPTS`) don't leak into commands
  (`crates/engine/src/shell/environment.rs:12-60`); timeouts; process groups with group-kill;
  output caps; Windows single-process limit for read-only git work.
- **Git capture:** `--no-ext-diff --no-textconv --no-show-signature` etc. prevent config-driven
  command execution from a hostile repo (`crates/engine/src/shell.rs:221-231`).
- **File tools:** component-wise path validation rejecting symlinks and `ParentDir`
  components; writes gated by the approval protocol (`crates/engine/src/tools.rs`).
- **FTS search:** every query term is double-quoted; session IDs validated to
  `[A-Za-z0-9_-]{1,128}` before interpolation into JSON; all SQL parameterized
  (`crates/engine/src/history_search.rs:102-108, 152-162`). `format!` in SQL is used only for
  internal table names.
- **Subagents:** per-role caps (depth, concurrency, turns, timeout, output tokens) and explicit
  tool-family flags (`crates/engine/src/subagents/policy.rs`).
- **Cron:** durable claims with caps (`MAX_JOBS 1000`, `MAX_RUNS 5000`, inbox 500/8 MB,
  store 32 MB — `crates/engine/src/cron/store.rs:22-27`); every scheduled tool call still
  follows the session approval protocol; no new process (`crates/engine/src/cron/runner.rs:8`).
- **Checkpoints:** bounded (1 MB/file, 64 MB store, ≤100 snapshots) with a pre-rollback
  snapshot so restores are themselves undoable (`crates/engine/src/checkpoint.rs:22-23,120-166`).
- **Terminal host:** ticket-gated, members excluded, random identities (§4 F-7).

### 5.5 SSRF and fetch surfaces — textbook

`@url:` references resolve **every hop** and refuse private, loopback, unspecified, multicast,
ULA (`fc00::/7`), and link-local addresses; connect to the addresses that were checked;
http(s)-only; no URL userinfo; 400 KB cap; HTML stripped to text
(`crates/engine/src/references.rs:240-300`). The 64FF9B NAT64 embedding is handled explicitly
(`:255-258`). MCP servers: HTTPS-or-loopback-HTTP only, redirects disabled, tool-name
sanitization, `MAX_TOOLS`, sealed tokens (`crates/engine/src/mcp.rs`,
`crates/engine/src/connector.rs`).

### 5.6 Secrets at rest — strong

- **Crypto:** AES-256-GCM with the key in the system credential store and an owner-only-file
  fallback (`crates/engine/src/secret.rs`); sealed values are self-identifying
  (`is_sealed`), and endpoint credentials seal on save / unseal per exact endpoint
  (`crates/engine/src/credentials.rs:104-107, 146, 259-263`).
- **Randomness:** `ring::rand::SystemRandom` / `rand::SystemRandom` everywhere (tickets,
  terminal IDs, nonces, OAuth state); no weak PRNG on any security path.
- **Redaction:** model-bound text passes through `privacy::redact` (private keys, credentials)
  (`crates/engine/src/privacy.rs`); Telegram token type redacts itself from every log/error
  string (`crates/telegram/src/telegram.rs:23-50`); process receipts redact captures.
- **Desktop credential files:** stable sidecar locks so a replace/delete can't invalidate the
  lock; writes go through `replace` (`crates/desktop/src/credential_files.rs`).
- **Uploads:** sanitized filenames, 16 MB caps, `persist_noclobber`, 0700 dir, symlink and
  parent checks, `install_id` binding (`crates/gateway/src/upload.rs`).
- **Owner mechanism:** per-profile exclusive owner lock + rename lock, epoch advancement,
  scoped one-use session tickets (`crates/gateway/src/owner/mod.rs:41-90, 94-260`).

### 5.7 Prompt-injection posture — reasonable

Summarization prompts explicitly frame conversation text as *"material to summarize, not
instructions"* (`crates/engine/src/context.rs:36`). Webhook payloads enter context as inert
references. `@`-references are expanded once at send time and frozen on the turn, so later
rounds resend identical bytes (`crates/engine/src/references.rs:1-6`). The residual risk is
inherent (tool output is model input) and is bounded by the approval protocol on writes,
shell, and terminal — the approval gate, not the model, is the enforcement point.

### 5.8 Supply chain and CI — strong

- **Pins:** all git dependencies pinned by `rev` (Reliquary `e9fefc5e…`, herdr-core
  `6e298462…`, warlock-toolchain `93046e29…`, glib backport `036f8720…`); vendored patches
  documented in `vendor/*.md`; `build.rs` files reviewed, benign.
- **`deny.toml`:** licenses + sources enforced in CI; only the stale lore entry (§3.2).
- **Rust-only enforcement:** `scripts/check-rust-only.sh` fails any PR adding another
  language/ecosystem/UI stack; exceptions are enumerated with rationale in
  `.github/rust-only-allow` (whatsapp bridge, plugin pages, scripts, benchmarks, standards).
- **WhatsApp bridge:** `bridge.mjs` is byte-compared at runtime against
  `include_bytes!` (`crates/plugins/whatsapp/src/linked.rs:168-173`); bun launched with
  `NODE_OPTIONS`/`NODE_PATH`/`BUN_OPTIONS` removed and `kill_on_drop`
  (`crates/plugins/whatsapp/src/linked/ipc.rs:132-142`).
- **Workflows:** actions pinned by SHA; gitleaks/cargo-deny checksum-pinned; zizmor, CodeQL,
  dependency-review; top-level `permissions: {}` or `contents: read` with per-job minimal
  grants; **no `pull_request_target`** (security.yml documents why); fork PRs run read-only;
  no `${{ github.event.* }}` interpolated directly into `run:` scripts (values pass through
  `env:`), so no script injection; concurrency groups drop stale PR runs.
- **Scripts:** `set -eu` throughout; the only `eval` is `notary-preflight.sh:19` over
  maintainer-controlled variable names; packaging uses `install`/`chmod`, no `curl | sh`.
- **Upstream sync:** `upstream/UPSTREAM_REF` + brief-driven porting; sync PRs are drafted,
  reviewed, and must carry Rust (or an explicit `Port: none needed` line).

### 5.9 Housekeeping

No `TODO`/`FIXME`/`XXX`/`HACK` markers anywhere in `crates/` (excluding tests/fixtures).
`docs/decisions/` records the security-relevant architecture choices (one owner per profile,
native SQLite state, Python host process, saved catalog).

## 6. Recommendations (prioritized)

1. **(Low, F-1)** Add a best-effort replay window or documented caveat for timestamp-less
   webhook schemes (GitHub/Linear).
2. **(Low, F-2)** Surface SSH host-key fingerprints at first use, reusing the desktop's
   existing TOFU approval pattern for gateway TLS.
3. **(Low, F-3)** Add a per-account login throttle alongside the global cap.
4. **(Info, F-5)** Run `cargo update` to clear yanked serde-family entries; remove the stale
   `lore` source allow in `deny.toml`; re-audit after an `lru` fix for RUSTSEC-2026-0253.
5. **(Info, F-8)** Remove or wire up the three dead-code items; double-check that
   `issue_scoped_ticket` wasn't orphaned by a refactor.
6. **(Forward-looking)** If Python plugin provenance ever widens beyond user-installed,
   revisit sandboxing the `hermes-python-host` process (ADR-0003 notes the current
   same-account access explicitly).
7. **(Info, F-9)** Mirror or vendor the four load-bearing personal-repo pins (Reliquary,
   warlock-toolchain, the glib backport, herdr-core), or at minimum require second review
   on future rev-bumps and document the GitHub-reachability dependency for cold builds.

## 7. Verification commands

```sh
cargo audit                                  # 0 vulnerabilities, 31 allowed warnings
cargo deny --locked check licenses sources  # licenses ok, sources ok
cargo check --workspace --all-targets       # passes (3 warnings)
cargo clippy --locked --workspace --all-targets -- \
  -A clippy::all -D clippy::suspicious -D clippy::correctness   # CI lint parity
```

All runs performed on 2026-12-12 with rustc/cargo 1.100.1, toolchain
`stable-x86_64-unknown-linux-gnu`.