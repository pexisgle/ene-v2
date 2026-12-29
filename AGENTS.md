# Working on ene

Read README.md and the specifications under docs/ for the area you touch before changing behavior.

## Two implementations and one target

| | Legacy | New crates | Target design |
| --- | --- | --- | --- |
| Where | `legacy/` | `apps/ene-host` and the new crates below | docs/ and DESIGN.md |
| Status | The complete app, frozen | Being built beside it; text conversation so far | Partly implemented by the new crates |
| Trust it for | How the desktop app behaves now | What is already built | Where ene is going |

- Any other crate named in docs/ or under "Target design" below, such as `apps/ene-desktop` or `ene-plugin-memory`, does not exist yet. Do not look for it.
- A difference between the code and docs/ is expected, in the new crates too. Do not rewrite one to match the other unless that is the task.

The workspace today:

- New: `apps/ene-host`, `crates/ene-domain`, `crates/ene-protocol`, `crates/ene-plugin-abi`, `crates/ene-store`, `crates/ene-host-kernel`, `crates/ene-plugin-providers` and `crates/ene-client-sdk`.
- Legacy: `legacy/ene-host` (package `legacy-ene-host`), `legacy/ene-client`, `legacy/ene-core` and `legacy/ene-rpc` (Connect-RPC).
- Shared: `crates/ene-sidecar`, `crates/ene-workspace`, `crates/ene-platform-os`, `crates/ene-vrm-wgpu` and `host-plugins/web-search` (which still uses `ene-core`).

## Always

- **Keep features.** When safety would cost a feature, let routine work through and ask the companion or the person only at the doubtful point. State what cannot be prevented instead of claiming it is.
- Keep the workspace dependency graph acyclic.
- Run model, plugin and external IO in cancellable jobs, and check the identity of a completion before applying it.
- Use `anyhow` for internal errors and translate them at the boundary. Keep credentials and private context out of diagnostics.
- Test every change to an approval, identity or safety invariant.

## New crates

- Build new features here, following "Target design" below. Where the code still follows an earlier design, move it only when that is the task.
- `cargo deny` keeps `ene-host-kernel` and `ene-store` out of plugins and clients: only `apps/ene-host` wires the kernel. Do not widen its `wrappers` to get a build through.
- Keep dialogue logic out of `apps/ene-host`. It only connects HTTP and WebSocket to the kernel and the built-in plugins.

## Legacy code

- Fix only bugs that block daily use. Add no features, and never make a new crate depend on `legacy/`.
- Change host state only on the single actor.
- Translate failures into Connect statuses.
- Never publish a tool call before its approval is bound to the exact receiver, the normalized arguments and the applicable run or device.
- Keep pure approval and prompt rules in `ene-core`. Share the generated RPC types directly between host and desktop.
- Keep window, tray, observation and input code in `ene-platform-os` and at the edge of `ene-client`.

## Target design

Read [principles](docs/principles.md) first when touching target design docs or resolving trade-offs.

The detailed specs (types, DB columns, states, frames, limits) are a starting point. When the implementation shows a problem with one, change it and update docs/ in the same change. This does not cover the principles or the safety invariants below.

**Crate boundaries** ([architecture](docs/architecture.md))

- Separate `ene-domain` (pure types and invariants), `ene-protocol` (HTTP + WebSocket DTOs and JSON Schema), `ene-plugin-abi` (the `Extension`, `ModelProvider` and `WorkHarness` contracts), `ene-store` and `ene-host-kernel`.
- `ene-host-kernel` builds client notifications and snapshots directly as `ene-protocol` types. It holds no HTTP or WebSocket transport.
- Host plugins (`ene-plugin-*`) and sidecar plugins (`apps/ene-plugin-local-runtime`) depend only on `ene-plugin-abi`, `ene-workspace` and `ene-sidecar`: never on the kernel, `ene-store` or each other.
- `ene-client-sdk` depends only on `ene-protocol`.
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
3. `FrozenCall` + read-only `ToolApprovalContext`: the target, tool, arguments and scope cannot change after the hooks start, while hooks receive task goal and prior-step observation context for 1-roundtrip Auto screening (`static rules -> decision model -> companion / user`).
4. Plugin management stays off the AI tool table, and `on_stimulus` cannot forge the person's words or raise urgency.
5. A confirmation marked `answerer: user` passes only on the person's own answer. The companion may absorb the ones marked `companion` when conversation context already authorizes them. When hooks disagree, `user` wins.

**Sandbox**

- `ene-sidecar` runs the official `shell` in a lightweight unprivileged OS sandbox as a standard tool/Node-side guard against mistaken writes outside the dedicated work folder. It is not a kernel invariant, and on Windows it never recursively rewrites Low-Integrity labels onto broad parent user folders (see [the Windows test results](docs/research/windows-sandbox.md)).

**Plugins** ([plugins](docs/design/plugins.md))

- Keep every Host plugin, including `ene-plugin-memory` and `ene-plugin-approval`, replaceable through `/v1/plugins/*` and the standard hooks (`on_compact`, `before_turn`, `before_tool`). Add no core route for one plugin.
- `before_tool` hooks only return verdicts. The kernel owns the confirmation card, its storage and the resume.
- Never turn a plugin off on the person's behalf.

## Checks

- `just verify`: `buf lint`, formatting and clippy with warnings denied.
- `just test`: `cargo nextest run --workspace --locked`.
- For a change to docs/ only, check the relative links and anchors instead.
