---
name: verify-ene-host
description: Verify the real ene-host through its authenticated Connect API. Use for ene companion settings, provider setup, chat history, state synchronization, or approval policy changes that need proof from an isolated host.
---

# Verify ene-host

ene's primary user interface is the GPUI desktop client and VRM overlay. This skill drives
the real host endpoints that the desktop calls. The [feature map](features/README.md)
records the desktop entry points and the corresponding Connect recipes. Use
[`host.proto`](../../../crates/ene-rpc/proto/host.proto) for request and response fields.

## Launch

From the checkout root, use the [repo build prerequisites](../../../README.md#ビルドと起動)
and Python 3.9 or newer. Run this in a terminal you can keep open. Use a fresh ID in
place of `smoke` for each run. On Linux, `nix develop` supplies Python and the build
tools. Follow the [Linux walkthrough](references/linux.md) for the desktop and API drives.

```powershell
python .agents/skills/verify-ene-host/scripts/host.py run smoke
```

Use `python3` if that is your interpreter command, or prefix `python` with `uv run --offline`
if uv manages an installed Python. The launcher runs `cargo build --locked -p ene-host`
using the checkout’s build cache. It starts the host with new state and runtime directories
and `--bind 127.0.0.1:0`. The scratch installation includes the built-in plugins beside its executable. Model connections, credentials, user plugins and workspace start empty. The host
initializes storage and creates the default character and companion with ID `ene`.
A `READY ene-host` line confirms the authenticated snapshot is usable.

Each host run has its own port, process, and state. For a desktop UI check, use
`--config-dir` to give the client fresh preferences and avatar layout. After the host is
ready, run this from the checkout root in a terminal without other `ENE_DESKTOP_*` overrides.

```powershell
$scratch = 'target/verify-ene-host/runs/smoke/scratch'
New-Item -ItemType Directory -Force -Path "$scratch/workspace" | Out-Null
$env:ENE_DESKTOP_WORKSPACE = (Resolve-Path "$scratch/workspace").Path
cargo run --locked -p ene-client -- --connect-only --connection "$scratch/runtime/connection.json" --config-dir "$scratch/desktop" --open-settings
```

Use the Windows Computer Use app to drive the [companion rename](features/companion-profile.md#driving-it-with-desktop).
On Windows, also start the client once without `--open-settings` and inspect the
composited desktop. The avatar and conversation window should be visible, with
the desktop showing through around them. Open Settings and verify the heading
and controls are visible. A window or accessibility tree alone cannot confirm
that the UI is rendered.
Capture the corresponding window or tray state and quit the client with `ene を終了`
before stopping the scratch host. If the tray is unavailable, stop the client process
you launched by its recorded PID.

## Doctor

From a second terminal, run this when starting a drive, after a restart, or when a response
looks wrong.

```powershell
python .agents/skills/verify-ene-host/scripts/host.py doctor smoke
```

Require exit 0 and `READY ene-host`. The doctor uses discovery from the run's private
runtime directory. It verifies that the authenticated snapshot has a cursor and reports the
version of the binary staged for this run. The same endpoint must return HTTP 401 without
the Owner token. On failure, check `evidence/host.log` in the run directory.

## Drive

The [feature map](features/README.md) links to the Bash and PowerShell 7 recipes. For
PowerShell, set up the second terminal once per run.

```powershell
$python = 'python'
# If using uv, replace the preceding line with $python = (uv python find --offline).Trim()
$scripts = '.agents/skills/verify-ene-host/scripts'
$run = 'target/verify-ene-host/runs/smoke'
$evidence = "$run/evidence"
$env:ENE_HOST_CONNECTION = "$run/scratch/runtime/connection.json"
function ene { & $python "$scripts/connect.py" @args }
ene rpc ene.host.v2.HostService/GetSnapshot
```

In Bash, set `export ENE_HOST_CONNECTION=target/verify-ene-host/runs/smoke/scratch/runtime/connection.json`
and run `python3 .agents/skills/verify-ene-host/scripts/connect.py rpc ene.host.v2.HostService/GetSnapshot`.
The helper accepts JSON or `@file` and reads the current credential on each call.

## Evidence

Keep the command or request body, HTTP status, exit code, and response or event in
`target/verify-ene-host/runs/<run-id>/evidence/`. Name the feature and the entry point.
For mutations, use an independent read of the resulting state and restart the real host
when the claim is persistence. Use synthetic inputs. Keep the discovery file, Owner token,
provider keys and private data out of the evidence. Save UI evidence from the actual UI
when the claim concerns a desktop entry point.

## Cleanup

Enter `quit` in the launch terminal on success or after a failed drive. EOF or Ctrl+C
also closes the supervised host. Use `restart` in that terminal to close and relaunch the
host against its existing scratch state. Wait for a new `READY` before driving again.
On quit, confirm that `scratch/` is gone and `evidence/` still contains the recorded proof.
The build cache is reused across runs.

## Helpers

- `python .agents/skills/verify-ene-host/scripts/host.py run smoke` builds and supervises the host.
- `python .agents/skills/verify-ene-host/scripts/host.py doctor smoke` checks the running host.
- `python .agents/skills/verify-ene-host/scripts/model_fixture.py` prints a disposable
  loopback endpoint for [provider setup and chat](features/provider-setup.md#driving-it-with-connect).
  It lists model `fixture` and replies `apricot` to ordinary and streaming completions.
  Run it in a separate terminal and stop it with Ctrl+C after the last provider-backed drive.
- `ene rpc ene.host.v2.HostService/GetSnapshot '{}'` makes a unary call.
- `ene stream ene.host.v2.HostService/Subscribe '{}' --count 1 --timeout 10` reads one Connect data message.
  Exit 3 means the requested message count was unavailable before the stream ended or timed out.
