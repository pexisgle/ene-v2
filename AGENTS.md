# Working on ene

Read README.md and the specifications under docs/ for the area you touch before changing behavior.

## Two designs live here

| | Current code | Target design |
| --- | --- | --- |
| Where | `Cargo.toml` members, their code and tests | docs/ and DESIGN.md |
| Status | What runs today | Not implemented yet |
| Trust it for | How ene behaves now | Where ene is going |

- The workspace today: `apps/ene-host`, `apps/ene-client`, `crates/ene-core`, `crates/ene-rpc` (Connect-RPC), `crates/ene-sidecar`, `crates/ene-workspace`, `crates/ene-platform-os`, `crates/ene-vrm-wgpu` and `host-plugins/web-search`.
- A crate named only in docs/ or under "Target design" below does not exist yet. Do not look for it.
- A difference between the code and docs/ is expected. Do not rewrite one to match the other unless that is the task.

## Always

- **Keep features.** When safety would cost a feature, let routine work through and ask the companion or the person only at the doubtful point. State what cannot be prevented instead of claiming it is.
- Keep the workspace dependency graph acyclic.
- Run model, plugin and external IO in cancellable jobs, and check the identity of a completion before applying it.
- Use `anyhow` for internal errors and translate them at the boundary. Keep credentials and private context out of diagnostics.
- Test every change to an approval, identity or safety invariant.

## Current code

- Change host state only on the single actor.
- Translate failures into Connect statuses.
- Never publish a tool call before its approval is bound to the exact receiver, the normalized arguments and the applicable run or device.
- Keep pure approval and prompt rules in `ene-core`. Share the generated RPC types directly between host and desktop.
- Keep window, tray, observation and input code in `ene-platform-os` and at the edge of `ene-client`.

## Target design

**Crate boundaries** ([architecture](docs/architecture.md))

- Separate `ene-domain` (pure types and invariants), `ene-protocol` (HTTP + WebSocket DTOs and JSON Schema), `ene-plugin-abi` (Host plugin contract), `ene-store` and `ene-host-kernel`.
- Host plugins (`ene-plugin-*`) and sidecar plugins (`apps/ene-plugin-local-runtime`) depend only on `ene-plugin-abi`, `ene-workspace` and `ene-sidecar`: never on the kernel, `ene-store` or each other.
- `ene-client-sdk` depends only on `ene-protocol`.
- Keep window, tray, observation and input code in `ene-platform-os` and at the edge of `apps/ene-desktop`, which bundles local `Node` helpers such as `apps/ene-node-computer-use`.

**Kernel**

- Change host state only through the typed `CoreCommand` / `CoreEvent` state machine.
- Translate failures into typed HTTP / WebSocket `ErrorReason` responses.
- Bind each paired device token to its `client_id` and to the `presence` / `node` roles.
- Treat voice transcripts and typed text alike.

**Safety invariants the kernel enforces** ([work](docs/design/work.md))

1. Veto: one `Deny` from a `before_tool` hook is final.
2. Fail-closed: a `critical` hook of a plugin the person has enabled blocks the call while it is down.
3. `FrozenCall`: the target, tool, arguments and scope cannot change after the hooks start.
4. Plugin management stays off the AI tool table, and `on_stimulus` cannot forge the person's words or raise urgency.
5. A confirmation marked `answerer: user` passes only on the person's own answer. The companion may answer the ones marked `companion`.

**Sandbox**

- `ene-sidecar` runs the official `shell` in an unprivileged OS sandbox. It guards against mistaken writes outside the work folder. It is not a kernel invariant or a boundary against hostile code.
- Protection of secret paths differs by OS. Check the table in [work](docs/design/work.md) before relying on it, and [the Windows test results](docs/research/windows-sandbox.md) before changing the Windows part.

**Plugins** ([plugins](docs/design/plugins.md))

- Keep every Host plugin, including `ene-plugin-memory` and `ene-plugin-approval`, replaceable through `/v1/plugins/*` and the standard hooks (`on_compact`, `before_turn`, `before_tool`). Add no core route for one plugin.
- Never turn a plugin off on the person's behalf.

## Checks

- `just verify`: `buf lint`, formatting and clippy with warnings denied.
- `just test`: `cargo nextest run --workspace --locked`.
- For a change to docs/ only, check the relative links and anchors instead.
