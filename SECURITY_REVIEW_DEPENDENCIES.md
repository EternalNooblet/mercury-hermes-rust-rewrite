# Security Review — Pinned Personal-Repository Dependencies

Companion to [`SECURITY_REVIEW.md`](SECURITY_REVIEW.md) (finding F-9). This document covers
the source code that the Mercury build pulls in from personal GitHub repositories at build
time — the code that the main review explicitly scoped out ("trusted by pin, not by review").

- **Date:** 2026-12-12
- **Branch:** `security-review-2026-12-12`
- **Method:** every pinned revision was located in cargo's git checkout cache
  (`~/.cargo/git/checkouts/`), its HEAD verified to equal the full 40-character pin in
  `Cargo.lock`, and then reviewed at its trust boundaries: crypto and key custody, SQL,
  process spawning, network surfaces, file/permission handling, `unsafe` distribution,
  build scripts, and the repos' own security documentation. This is a boundary review of
  ~550k lines, not a line-by-line audit.

## 1. Scope — the actual linked surface

Mercury links **43 crates from five personal-repo sources** (the fifth, lodestone, is
transitive via `reliquary-vector-store` and was not catalogued in the main report's F-9
table; that table is corrected below):

| Source repo | Pin (verified exact) | Linked crates | Role in Mercury |
|---|---|---|---|
| `Lokee86/Reliquary` | `e9fefc5e3d525aba4de6cf1179351962bf6a440e` | 26 + root package `reliquary-memory` 0.3.0 | Profile memory, governance policies, owner sessions, vector store |
| `Lokee86/warlock-toolchain` | `93046e298808bef9a24456c19199adce84c49c0c` | 12 (`warlock-operations`, `lexicon*`, `arcana`, `pitlord-*`) | Repository analysis operations (58 tools), code indexing |
| `Lokee86/lodestone` | `ba67b28a463b63c65e9dbe1120bd8205f1784cdd` | 2 (`lodestone-core`, `lodestone-packed`) | Memmapped vector storage under Reliquary |
| `Lokee86/hermes-rust-rewrite` | `036f8720136dac1200992639b648b968623e6583` | 1 (`glib` 0.18.5 backport) | GTK3 webview dependency on Linux |
| `herdrdev/herdr-core` | `6e2984629fcd600b0165f69b2e5b0bda5985ec1c` | 2 (`herdr-core`, `ghostty-vt`) | Terminal host (`embedded-herdr` feature) |

Note on authorship: `Lokee86` commits to Mercury from `otstructures@gmail.com` (shared with
`Brian Fernstrom`) and to the Reliquary/glib repos from
`176702987+Lokee86@users.noreply.github.com` — the same GitHub account, two email
identities. `herdrdev` is a separate account.

## 2. Verdict

**No Critical, High, or Medium findings.** The dependency code quality is comparable to
Mercury's own: honest security documentation, epoch-based authorization, parameterized SQL,
sealed credentials, and deterministic builds. New observations are recorded as D-findings
below (all Low/Info).

## 3. Per-repo review

### 3.1 `Lokee86/Reliquary` — 26 crates + root `reliquary-memory` (~304k lines)

**Authorization (governance).** `crates/reliquary-governance/src/policy.rs` implements a
policy catalog with member epochs, a `teams_epoch`, `trusted_issuers`, per-scope
delegation limits, and retired scopes/roles. All collections are `BTreeMap`/`BTreeSet`
(deterministic serialization/ordering). Delegation checks are an explicit enum
(`RoleDelegationCheck`, `EnrollMember`, `Member`, `BindScope`) rather than inferred from
shape — authorization decisions are structural.

**Crypto.** Two distinct, well-separated uses:

- *Switchboard credentials* (`crates/reliquary-switchboard/src/protected_config/`):
  AES-256-GCM via `ring::aead` with per-domain AAD; a master key stored in the **system
  keyring** (`keyring` crate) with a `Zeroizing` file fallback; a route-authentication
  HMAC-SHA256 key derived from the master key over a canonicalized document
  (`credentials.rs:28-78`).
- *Context delivery sealing* (`src/governance_service/context/seal.rs`): XChaCha20Poly1305
  with the nonce derived via `blake3::derive_key` under a domain-separated context string
  ("Reliquary Context delivery nonce version 1") plus a keyed hash of the binding; the
  payload digest is bound as AAD (`:151-157`). Domain separation and digest-bound AAD are
  the right patterns.

**SQL.** Fully parameterized. No `format!`-built SQL statements anywhere in the linked
crates (the `format!` hits are digests, labels, and event IDs). `rusqlite` 0.43 **bundled**
— SQLite is compiled from source into the binary, not linked to a system library.

**Owner key custody** (`src/governance_keys/owner_files.rs`): compare-and-swap install
(`UPDATE ... WHERE installed = 0 AND (witness IS NULL OR witness = ?3)`, `replaced != 1`
rejects), profile-id and owner-id binding checks, `IMMEDIATE` transactions, serialized
witness blobs. No TOCTOU gap in the install path.

**Sessions and files** (`crates/reliquary-owner-session/`): lease tokens that must be
presented at completion; owner-only file checks via `uid == geteuid() && mode & 0o077 == 0`
(`private_cache.rs:46`); Windows process-token query for the same property.

**`unsafe` (43 sites).** All platform/interop: Windows `LockFileEx`/`GetFileInformationByHandle`
FFI (`reliquary-container/src/lib.rs:231,850`), owner-session private cache (`LocalFree`),
chronos resolution. No hand-rolled memory management on data paths.

**Processes.** Git invocations use fixed argv (`external_source_workflow.rs:212`,
`project_correlation_workflow.rs:287`, `reliquary-project-environment/src/git_*.rs`);
`reliquary-container` re-execs its own binary for self-tests only.

**Network.** No listeners in the linked crates; outbound is `reqwest` blocking + rustls
(no insecure-cert flags). The repo's OAuth/loopback service code lives in the root package
but is exercised through the host-admission path (`src/host_admission.rs`: credential
bindings with explicit grants, separate approval capability for operator review).

**Note:** the repo's `vendor/quinn-proto` is *not* linked — Mercury's `[patch]` replaces
`reliquary-project-environment` with a vendored copy that drops the optional Lore history
(and its QUIC/telemetry stack). The `quinn` entries in Mercury's `Cargo.lock` come from
`reqwest`'s HTTP/3 feature, from crates.io.

### 3.2 `Lokee86/warlock-toolchain` — 12 crates (~156k lines)

**`warlock-operations` (2.4k lines — the only crate Mercury links directly).** A
prepare/execute split: `Workspace::prepare(name, arguments)` produces a `PreparedCall`
carrying an approval description and enumerated effects ("write a report artifact to the
profile"), and `execute(approved)` runs it — the host (Mercury's gateway) owns the decision
(`workspace.rs:36-56,199`). Workspace confinement: the checkout root must contain `.git`
(or an ancestor must, rejecting subdirectory selections), artifact data is confined under
the profile directory and must not equal the checkout, directory `Handle`s pin both roots
against rename/symlink substitution, and a live `authorized` callback is consulted for
tool calls and watcher work (`workspace.rs:117-200`).

**`lexicon`.** Git access is argv-fixed (`rev-parse`, `show HEAD:source/<path>` — the
`HEAD:` prefix neutralizes leading-dash argument injection, and the rev-spec form confines
paths to the repository tree). Language adapters spawn *configured* programs (node for
TypeScript, an executable for C#, `consumer/process.rs` runs `definition.command`) —
arbitrary-program execution by design; the trust boundary is the user's adapter
configuration, which matches Mercury's plugin model.

**`arcana`.** The embedding endpoint client is **plain HTTP only** (`vector/http.rs:14-24,90`
— "Arcana currently requires plain HTTP"). Fine for a local embedding server; it means
embedding traffic is unencrypted if the endpoint is ever remote. (D-3)

**`unsafe`: 2 sites in the entire repo.** `pitlord-*` crates are analysis/report generators
with writer injection (`run_with_writers`) — testable, no process/file surprises found.

### 3.3 `Lokee86/lodestone` — 2 crates (4.1k lines)

A memmapped vector store, reviewed essentially in full:

- Segment files carry 8-byte magics (`LDSPRF02`, `LDSMAN02`, `LDSSEG02`) and a **blake3
  checksum over the whole mapping**, verified at open before any parsing
  (`packed_store/segment.rs:34-47`).
- Headers are validated field-by-field (dimensions, zero-padding checks, counts) before
  use; untrusted mmap bytes become `f32` slices only via `bytemuck::try_cast_slice`
  (fallible), not `cast_slice` (`segment.rs:68`).
- Generations are staged and installed atomically with digests
  (`publication.rs:109-161`), including a Windows `MoveFileExW` write-through replace.
- Search input is validated (`validate_query`) and identities validated (`validate_identity`).
- `unsafe`: mmap + `MoveFileExW` only. The store reads its own dedicated directory, so the
  trust boundary is local-file integrity, which the checksums cover.

**Clean.**

### 3.4 `Lokee86/hermes-rust-rewrite` — glib 0.18.5 backport (1 crate)

The minimal, fully-documented backport pattern:

- Commit 1 imports the crates.io `glib` 0.18.5 package from gtk-rs revision `42b9caf9`,
  with the **original archive SHA-256 recorded** in `MERCURY.md`.
- Commit 2 (`036f872`) is a **4-line fix**: pass `&mut p` instead of `&p` to
  `g_variant_get_child`, applying upstream gtk-rs-core `05dff0ee` for
  `RUSTSEC-2024-0429` / `GHSA-wrw7-89jp-8q8g`.
- `MERCURY.md` explains that the version still reads 0.18.5, so version-based scanners will
  keep showing the advisory — and Mercury's lint job already accounts for this
  (`SECURITY.md:19` of the main repo skips that RUSTSEC only for the pinned backport).

**Textbook.** The 2,252 `unsafe` hits in this checkout are the stock glib FFI crate, not
Mercury changes.

### 3.5 `herdrdev/herdr-core` — 2 crates (~39k lines)

**Its own security model is unusually honest** (`docs/security.md`): "Core runs commands
with your account's access. It is not a sandbox or a permission broker for agents. Anyone
who can connect to its API can run commands, read and change files, and control its
terminals with that access." Concretely: Unix socket in 0700 state directories, **no API
password and no per-client permission checks**; Windows named pipes with integrity labels;
remote trust delegated entirely to SSH; sessions are not security boundaries.

This is compatible with Mercury's deployment **because Mercury's gateway is the permission
broker in front of it**: the terminal surface is ticket-gated and members are excluded
(main report §5.4/F-7). The compensating control is verified — but it means anything else
that ever exposes herdr-core's socket inherits an unauthenticated-within-account surface
(D-2).

**Execution surface** (`crates/herdr-core/src/exec.rs:140-200`): `env_clear()` plus a
controlled environment rebuild, process groups enforced ("Never run uncontained" — spawn
fails if group creation fails), `kill_on_drop`, timeout selection, 8 MB base64 input cap,
concurrency slots, and per-exec token files for tracking. `files.rs:168` creates files
0600 with explicit mode on temp-then-rename.

**`ghostty-vt`** is a 3-file binding crate to `libghostty-vt`, built at build time by
`build.rs` running **Zig** against the vendored `ghostty-org/ghostty` **git submodule
pinned at `1e5cdb865807abc990181efb8ebfa9122955cce2`** (full submodule content is present
in the cargo checkout; 809 Zig files). Build flags: `-Doptimize=ReleaseFast
-Dcpu=baseline` (deliberate: released binaries run on other CPUs). The terminal-emulator
parser — the main untrusted-input surface (escape sequences from arbitrary programs) — is
upstream Ghostty's code, not a personal fork of it.

**Build-time toolchain dependency:** building herdr-core requires Zig. This is the source
of Mercury's packaging-time "Fetch Herdr Zig dependencies" step (`docs/development.md:38`
of the main repo): translate-c bundle hash-checked against Ghostty's pinned manifest, a
30-second Codeberg git prefetch for new pins, and Wuffs lazy archives over HTTPS with
retry and Zig package hash verification. The supply chain therefore extends beyond cargo
into Codeberg/HTTPS fetches — but every fetched artifact is hash-pinned
(D-1, Info).

## 4. New findings

### D-1 (Info) — Supply chain extends beyond cargo: Zig toolchain + hash-pinned fetches

herdr-core builds vendored Ghostty with Zig at build time; packaging additionally fetches
translate-c (Codeberg) and Wuffs (HTTPS) against pinned hashes. All artifacts are
hash-verified, and the bundled translate-c source ships in-repo
(`vendor/herdr-translate-c/README.md`, archive SHA-256 recorded). Risk is limited to
availability (cold builds need network + a Zig toolchain), not integrity.

### D-2 (Info) — herdr-core has no per-client authorization

Documented and deliberate. Mercury's ticket-gated terminal surface is the compensating
control (verified in the main review). Any future consumer of herdr-core's socket must not
assume the host mediates access. Worth a one-line note in Mercury's operator docs wherever
the terminal host is described.

### D-3 (Low) — Arcana embedding endpoint is plain HTTP only

`arcana/src/vector/http.rs` accepts only `http://` URLs by design. Local embedding servers
are fine unencrypted; if the endpoint is ever pointed at a non-loopback host, embedding
vectors and queries traverse the network in cleartext. Recommend the host (or docs) restrict
the configured endpoint to loopback, or Arcana adds an HTTPS path later.

### D-4 (Info) — Adapter model executes user-configured programs

Lexicon adapters and consumers spawn configured executables (node, C# tools,
`definition.command`). Same-account execution by design; trust boundary is configuration
provenance. Consistent with Mercury's own plugin posture (main report F-4).

### D-5 (Info) — Scanners will keep flagging the glib backport

`RUSTSEC-2024-0429` remains associated with version 0.18.5 even though the fix is applied.
Both repos document this (glib `MERCURY.md`; main repo `SECURITY.md:19`). No action beyond
keeping the skip scoped to the pinned backport, which is already the case.

### D-6 (Info) — Per-repo locks vs. the shipped lock

Each dependency repo carries its own `Cargo.lock` covering its dev/bench/test builds; only
the merged Mercury lock governs what ships. The merged lock is what `cargo audit` covered
(0 vulnerabilities). Their dev-dependency trees are not security-relevant for shipped
binaries.

## 5. What was verified, and how

```sh
# pin verification (all four/five HEADs equal the full Cargo.lock SHAs)
git -C ~/.cargo/git/checkouts/reliquary-74e5a5fa055e094d/e9fefc5 rev-parse HEAD   # e9fefc5e…
git -C ~/.cargo/git/checkouts/warlock-toolchain-6578cad43e73b2a7/93046e2 rev-parse HEAD  # 93046e29…
git -C ~/.cargo/git/checkouts/lodestone-a7bc544d9f7c3455/ba67b28 rev-parse HEAD   # ba67b28a…
git -C ~/.cargo/git/checkouts/hermes-rust-rewrite-a58a83ded3dc028a/036f872 rev-parse HEAD  # 036f8720…
git -C ~/.cargo/git/checkouts/herdr-core-120e0152b949989d/6e29846 rev-parse HEAD  # 6e298462…
```

Boundary checks performed per repo: linked-crate inventory from `Cargo.lock`; `unsafe`
distribution; `Command::new`/git spawns; SQL construction (`format!` vs parameters);
network listeners and clients; crypto primitives and key custody (keyring/master keys,
seal nonce derivation, CAS installs); file permission handling (0600/0700, uid+mode
checks); `build.rs` network behavior; the repos' own `SECURITY.md`/`docs/security.md`/
`MERCURY.md` claims vs. code.

**Bottom line:** the personal repos hold up. The pins are exact, the code matches its own
documentation, and the two structural risks that remain — personal-account governance
(main report F-9) and the Zig/Codeberg packaging fetches (D-1) — are availability/
governance concerns rather than integrity concerns, because every artifact is hash-pinned.