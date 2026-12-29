---
name: verify-ene-host
description: Verify the real ene-host through its authenticated HTTP `/v1/*` API and Control WebSocket. Use for ene companion settings, provider setup, chat history, state synchronization, or pairing changes that need proof from an isolated host.
---

# Verify ene-host

The scripts here build the real host, start it on empty scratch state, and drive it
through the HTTP `/v1/*` API and the Control WebSocket (`/v1/ws/control`) the host
serves. They need the [build prerequisites](../../../README.md#ビルドと起動) and `uv`.
Run them from the checkout root, in PowerShell or Bash alike.

## Check everything

```sh
uv run .agents/skills/verify-ene-host/scripts/host.py check <new-name>
```

It takes every journey of [`journeys.py`](scripts/journeys.py), restarts the host, and
proves what was kept. Exit 0 means that all of them held. Otherwise the last line names the
journey and what it expected.

| Journey | What it proves |
| --- | --- |
| `connection` | A caller without the owner's token gets HTTP 401. The Control WS begins with a snapshot, before and after a restart. |
| `no_model` | Without a dialogue model a sent message ends its turn as failed, with a reason, and the words come back. |
| `provider` | A connection is saved, lists its models, answers a probe, and its model becomes the host's for dialogue; kept over the restart. |
| `conversation` | A message gets the reply `apricot`. Both are kept in the history, and the same words sent twice are taken once, also after the restart. A companion put to rest is not spoken to until it is called back. |
| `profile` | A companion is renamed, and an edit based on an older revision is refused; kept over the restart. |
| `pairing` | A new device applies with `client_nonce` (receiving `server_nonce` without `code`), the owner approves, the device collects its token once, uses it, is refused disabling `ene.approval` remotely, and is refused once revoked; the revocation is kept over the restart. |
| `host_settings_and_resources` | Host settings (`timezone`) save with optimistic locking and survive a restart; all five bundled plugins start enabled, `/v1/mind`, `/v1/skills`, `/v1/schedules`, `/v1/memories`, and `/v1/audit` work live and survive restart, and disabling a plugin causes its resource routes to return `409 plugin_disabled` until re-enabled. |

When a change adds something a person can do, add its journey. A journey is a generator that
yields where the host is restarted.

## Drive it by hand

`host.py run <new-name>` keeps the host open and prints the path of its `connection.json`.
Type `restart` to start it again on the same state, or `quit` to end it. In a second
terminal, set `ENE_HOST_CONNECTION` to that path:

```sh
uv run .agents/skills/verify-ene-host/scripts/connect.py GET /v1/history?companion_id=ene
uv run .agents/skills/verify-ene-host/scripts/connect.py watch --events 3
```

`connect.py` reads `endpoint`, `token` and `client_id` from the discovery file again for
every call, because each start of the host rewrites it. `model_fixture.py` prints the
address of a model server that answers `apricot` to everything:

```sh
uv run .agents/skills/verify-ene-host/scripts/model_fixture.py
```

## Evidence

Each run leaves `evidence/` in `target/verify-ene-host/<name>/`: `calls.jsonl` with every
call of a check and its answer, and `host.log`. The scratch state is removed. The owner's
token is never written there. Use made-up input, and keep keys and private data out of it.
