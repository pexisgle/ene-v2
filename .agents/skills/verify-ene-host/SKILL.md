---
name: verify-ene-host
description: Verify the real ene-host through its authenticated Connect API. Use for ene companion settings, provider setup, chat history, state synchronization, or approval policy changes that need proof from an isolated host.
---

# Verify ene-host

The scripts here build the real host, start it on empty scratch state, and drive it
through the calls the desktop makes. They need the
[build prerequisites](../../../README.md#ビルドと起動) and Python 3.9 or newer. Run them
from the checkout root, in PowerShell or Bash alike. With uv, write
`uv run --offline python` for `python`.

## Check everything

```sh
python .agents/skills/verify-ene-host/scripts/host.py check <new-name>
```

It takes every journey of [`journeys.py`](scripts/journeys.py), restarts the host, and
proves what was kept. Exit 0 means that all of them held. Otherwise the last line names the
journey and what it expected.

| Journey | What it proves | Where a person does it on the desktop |
| --- | --- | --- |
| `connection` | A caller without the owner's token gets HTTP 401. A subscription begins with a snapshot, before and after a restart. | Starting the desktop |
| `no_model` | Without a dialogue model the person is told so, the turn fails, and the words come back unsent. | Sending a message before the first setup |
| `provider` | A connection is saved, lists its models, answers a probe, and a model of it becomes the host's for dialogue. | 設定 → モデルの提供元, then モデル割り当て |
| `conversation` | A message gets its reply. Both are kept, and the same message sent twice is taken once. | The conversation window |
| `profile` | A companion is renamed, and an edit of an older revision is refused. | 設定 → コンパニオン → 編集 |
| `policy` | The owner's guidance is saved. | 設定 → 操作の確認 |

When a change adds something a person can do, add its journey. A journey is a generator that
yields where the host is restarted. The approval card and the call behind it have a test
of their own: `cargo nextest run -p ene-host -E 'test(approved_mcp_tool)'`.

## Drive it by hand

`host.py run <new-name>` keeps the host open and prints the path of its discovery file.
Type `restart` to start it again on the same state, or `quit` to end it. In a second
terminal, set `ENE_HOST_CONNECTION` to that path:

```sh
python .agents/skills/verify-ene-host/scripts/connect.py HostService/Subscribe --events 1
python .agents/skills/verify-ene-host/scripts/connect.py ChatService/GetHistory '{"companionId":"ene"}'
```

[`host.proto`](../../../crates/ene-rpc/proto/host.proto) has the services and their
messages. `model_fixture.py` prints the address of a model server that answers `apricot` to
everything.

## The desktop

The desktop is a window over the desktop behind it, so only a picture of the screen shows
that it works. Start it against the host above, with preferences of its own:

```sh
cargo run --locked -p ene-client -- --connect-only --connection <discovery-file> --config-dir <new-folder>
```

Look for the avatar and the conversation window with the desktop showing through around
them. Add `--open-settings` for the settings window. Drive the change you verify through its
controls, then read the result back with `connect.py`. Quit with `ene を終了` in the tray, or
close the conversation window, and check that the host still answers.

## Evidence

Each run leaves `evidence/` in `target/verify-ene-host/<name>/`: `calls.jsonl` with every
call of a check and its answer, and `host.log`. The scratch state is removed. The owner's
token is never written there. Use made-up input, and keep keys and private data out of it.
