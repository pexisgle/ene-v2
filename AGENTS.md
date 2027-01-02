# Working on ene

Read README.md and the specifications under docs/ for the area you touch before changing behavior.

## Two implementations and one target

| | Legacy | New crates | Target design |
| --- | --- | --- | --- |
| Where | `legacy/` | `apps/ene-host` and the new crates below | docs/ and DESIGN.md |
| Status | Frozen and no longer used | The host: text conversation, memory, schedules and approval verdicts so far | Partly implemented by the new crates |
| Trust it for | Nothing new | What is already built | Where ene is going |

- Any other crate named in docs/ or under "Target design" below, such as `apps/ene-desktop` or `ene-plugin-local-runtime`, does not exist yet. Do not look for it.
- A difference between the code and docs/ is expected, in the new crates too. Do not rewrite one to match the other unless that is the task.

The workspace today:

- New: `apps/ene-host`, `crates/ene-domain`, `crates/ene-protocol`, `crates/ene-plugin-abi`, `crates/ene-store`, `crates/ene-host-kernel`, `crates/ene-client-sdk`, and built-in plugins under `plugins/builtin/` (`ene-plugin-providers`, `ene-plugin-memory`, `ene-plugin-approval`, `ene-plugin-perception`, `ene-plugin-host-tools`).
- Legacy, outside the workspace: everything under `legacy/`, with its own plugins and packaging.
- Parked in `legacy/` until a new crate needs them: `legacy/ene-sidecar`, `legacy/ene-workspace`, `legacy/ene-platform-os`, `legacy/ene-vrm-wgpu` and `legacy/plugins/web-search`. Move one back into the workspace in the change that first uses it.

## Always

- **Keep features.** When safety would cost a feature, let routine work through and ask the companion or the person only at the doubtful point. State what cannot be prevented instead of claiming it is.
- Keep the workspace dependency graph acyclic.
- Run model, plugin and external IO in cancellable jobs, and check the identity of a completion before applying it.
- Use `anyhow` for internal errors and translate them at the boundary. Keep credentials and private context out of diagnostics.
- Test every change to an approval, identity or safety invariant.

## New crates

- **Build only what is used now.** Write the smallest implementation of the feature at hand, and add a type, field, route, table or option in the change that first uses it. docs/ records what comes later; the code holds no slot for it.
- Write one test per behavior, at the boundary its user sees. Before adding one, look for a test that already fails for the same bug.
- Build new features here, following "Target design" below. Where the code still follows an earlier design, move it only when that is the task.
- `cargo deny` keeps `ene-host-kernel` and `ene-store` out of plugins and clients: only `apps/ene-host` wires the kernel. Do not widen its `wrappers` to get a build through.
- Keep dialogue logic out of `apps/ene-host`. It only connects HTTP and WebSocket to the kernel and the built-in plugins.
- Keep module boundaries strict even when a helper is small: keep binary entrypoints (`main.rs`) to thin wiring, keep `cli.rs` as binary-only argument types and command dispatch, and place orthogonal concerns such as filesystem layout or discovery in dedicated modules (e.g. `paths.rs`). Manage workspace-wide lints (`unsafe_code = "forbid"`, `allow_attributes`, `allow_attributes_without_reason`) centrally in the root `Cargo.toml` and use `#[expect(..., reason = "...")]` for any necessary local suppression.
- **Delegate parsing, transport, and security plumbing to vetted crates.** Use standard ecosystem crates for URL/authority/IP validation (`url`, `std::net::IpAddr`), HTTP headers (`headers`), CORS and request tracing (`tower-http`), cron (`croner`), config layering (`figment`), and crypto/private file IO (`sha2`, `subtle`, `getrandom`, `private-fs`) rather than hand-rolled string splitting or protocol code. Never duplicate security validators across crates: place shared pure checks (such as loopback/URL guards) in `ene-domain` so every boundary enforces the same rules.
- **Keep crate roots thin and organize by cohesive domain modules.** Keep `lib.rs` and `main.rs` to module declarations, re-exports, and thin wiring; group related subsystems under parent modules (`foo.rs` + `foo/*.rs`, enforced by `clippy::mod_module_files`) and split handlers/subsystems by domain instead of accumulating flat top-level files or god modules.
- **Choose the simplest protocol and storage model for the required capability.** Do not persist short-lived ephemeral state (such as pairing invites) to SQLite or temporary disk files, and avoid multi-roundtrip custom state machines when an in-memory one-time flow or standard middleware achieves the same user-facing feature and security guarantees.
- **Centralize cross-cutting security boundaries.** Keep HTTP route tables and auth/CORS/guard layers in one auditable place (`route_layer` / `CorsLayer` / host guard) rather than scattering manual auth checks inside individual handlers.

## Legacy code

- Do not change `legacy/`, report its bugs or make a new crate depend on it. It stays only until the new desktop replaces it.
- It is kept to read, not to build: the workspace, the tests and CI leave it out.

## Target design

Read [principles](docs/principles.md) first when touching target design docs or resolving trade-offs.

The detailed specs (types, DB columns, states, frames, limits) are a starting point. When the implementation shows a problem with one, change it and update docs/ in the same change. This does not cover the principles or the safety invariants below.

**Crate boundaries** ([architecture](docs/architecture.md))

- Separate `ene-domain` (pure types and invariants), `ene-protocol` (HTTP/OpenAPI + WebSocket DTOs, MCP-aligned `Node` tool schemas), `ene-plugin-abi` (`remoc`-unified `Extension`, `ModelProvider`, `WorkHarness`, and `HostContext` contracts), `ene-store` (single `rusqlite` DB with 1 Writer + N Readers, Japanese FTS5, and namespaced plugin KV/index) and `ene-host-kernel`.
- `ene-host-kernel` builds client notifications and snapshots directly as `ene-protocol` types. It holds no HTTP or WebSocket transport.
- Built-in Host plugins (`plugins/builtin/ene-plugin-*`, including optional `ene-plugin-local-runtime`) are independent crates that depend only on `ene-plugin-abi`, `ene-workspace`, `ene-sidecar`, and external ecosystem crates (`rig-core`, `rmcp`, `agent-client-protocol`, `wgpu`): never on the kernel, `ene-store` or each other.
- `ene-client-sdk` depends only on `ene-protocol` (and pure ID/value types from `ene-domain`).
- Keep window, tray, observation and input code in `ene-platform-os` and at the edge of `apps/ene-desktop`, which bundles local `Node` helpers such as `apps/ene-node-computer-use`.

**Kernel**

- Run one resident loop per companion. Only that loop owns the companion's presence, running turn and queue: send it work instead of copying or changing that state elsewhere, and run at most one turn per companion ([resident loop](docs/design/core-concepts.md#コンパニオンごとの常駐ループ)).
- Take `Presence` operations over HTTP only (voice input uses the Voice WS), and use the Control WS for host notifications, connection declarations and `Node` traffic. A reconnect always gets a snapshot plus the missing history, never replayed events ([api](docs/api.md)).
- Translate failures into typed HTTP / WebSocket `ErrorReason` responses.
- Bind each paired device token to its `client_id` and to the `presence` / `node` roles.
- Keep each companion on at most one `Presence` at a time (last-caller handoff) with one continuous timeline (`messages` + `companion_timeline`). Do not split history into chat rooms.
- Keep "Head" (dialogue) unblocked: Head holds only pinned internal tools and non-blocking `work` delegation; all external/Node/MCP calls and `Interaction` waits run in concurrent `WorkSession`s.
- Treat voice transcripts and typed text alike.

**Safety invariants the kernel enforces** ([work](docs/design/work.md))

1. Veto: the strictest verdict of all `before_tool` hooks wins (`Allow` < `Ask` companion < `Ask` user < `Deny`). One `Deny` is final, even against an answered confirmation.
2. Fail-closed: a `critical` hook of a plugin the person has enabled blocks the call while it is down. The hooks run again, with the answer attached, right before a confirmed call executes.
3. `FrozenCall` + read-only `ToolApprovalContext`: the target, tool, arguments and scope cannot change after the hooks start, while hooks receive task goal, origin, prior-step observation context, and recent conversation turns for 1-roundtrip Auto screening (`static rules -> decision model -> companion / user`, with explicit `companion -> user` escalation).
4. Plugin management stays off the AI tool table (and native command-spawning plugin installs require local authorization), and `on_stimulus` cannot forge the person's words or raise urgency.
5. A confirmation marked `answerer: user` passes only on the person's own UI card answer (verified directly by the kernel) or a post-prompt `user.text` utterance (whose existence and ordering the kernel verifies while model intent parsing interprets consent). The companion may absorb the ones marked `companion` when conversation context already authorizes them, or escalate them to `user`. When hooks disagree, `user` wins.

**Sandbox**

- `ene-sidecar` runs the official `shell` in a lightweight unprivileged OS sandbox as a standard tool/Node-side guard against mistaken writes outside the dedicated work folder. It is not a kernel invariant, and on Windows it applies Low-Integrity (`LW`) labels strictly to `ene`'s dedicated `~/ene` workspace and `ene`-owned temp/cache directories—never to existing user folders referenced in conversation or broad parent user folders (see [the Windows test results](docs/research/windows-sandbox.md)).

**Plugins** ([plugins](docs/design/plugins.md))

- Keep every Host plugin (`plugins/builtin/ene-plugin-*`, including `ene-plugin-memory`, `ene-plugin-approval`, and `ene-plugin-local-runtime`, as well as external Rust plugin executables under `<state>/plugins/<id>/`) independently toggleable and replaceable through one unified `remoc` contract (`Extension` / `ModelProvider` / `WorkHarness` and `HostContext`, sharing atomic single-`rusqlite` namespaced KV & hybrid search index and `rig-core` native messages). Non-Rust integrations (external MCP servers via `rmcp`, external ACP agents, and OpenAI-compatible inference servers) connect through the corresponding standard Rust plugins rather than a separate plugin layer. Typed standard resource routes (`/v1/memories`, `/v1/mind`, `/v1/skills`, `/v1/schedules`, `/v1/audit`) dispatch to the active capability-providing plugin (returning a disabled error when turned off).
- `before_tool` hooks only return verdicts (`Allow` / `Ask` / `Deny`). The kernel owns the confirmation card, its storage and the resume.
- Never turn a plugin off on the person's behalf.

## Checks

- `just verify`: formatting and clippy with warnings denied.
- `just test`: `cargo nextest run --locked`.
- CI runs both on Linux and Windows, and on Linux `cargo deny check` and `cargo shear` (unused dependencies) too.
- For a change to docs/ only, check the relative links and anchors instead.
