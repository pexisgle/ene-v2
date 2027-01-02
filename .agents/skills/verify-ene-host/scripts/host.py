#!/usr/bin/env python3
# /// script
# requires-python = ">=3.11"
# dependencies = ["websockets>=13"]
# ///
"""Build a disposable ene-host, and drive it or keep it open to be driven."""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import time

from connect import Host, Refused
from journeys import JOURNEYS
from model_fixture import serve


REPO = Path(__file__).resolve().parents[4]
RUNS = REPO / "target/verify-ene-host"
EXE = "ene-host.exe" if os.name == "nt" else "ene-host"


def build(directory):
    """Builds the host, and answers a copy of it: Windows locks a running image."""
    command = ["cargo", "build", "--locked", "-p", "ene-host", "--message-format=json"]
    built = subprocess.run(command, cwd=REPO, check=True, stdout=subprocess.PIPE)
    artifacts = [json.loads(line) for line in built.stdout.splitlines()]
    binary = next(one["executable"] for one in reversed(artifacts) if one.get("executable"))
    return Path(shutil.copy2(binary, directory / EXE))


@contextmanager
def running(binary, scratch, log):
    """The host on its scratch state, from ready until it has stopped."""
    # Nothing of the person's own host may reach this one.
    env = {name: value for name, value in os.environ.items() if not name.startswith("ENE_")}
    command = [
        binary,
        "--state-dir", scratch / "state",
        "--runtime-dir", scratch / "runtime",
        "--credentials", "memory",
        "--assets-dir", REPO / "assets",
    ]
    # A stale discovery file would point at a host that is no longer running.
    (scratch / "runtime" / "connection.json").unlink(missing_ok=True)
    streams = {"stdin": subprocess.DEVNULL, "stdout": log, "stderr": subprocess.STDOUT}
    with subprocess.Popen(command, cwd=REPO, env=env, **streams) as process:
        try:
            ready(process, scratch / "runtime" / "connection.json")
            yield
        finally:
            stop(process)


def stop(process):
    """Stops the host as Ctrl+C does. Windows cannot send that to one child, so
    there it is ended outright."""
    if os.name == "nt":
        process.terminate()
    else:
        process.send_signal(signal.SIGINT)
    try:
        process.wait(timeout=15)
    except subprocess.TimeoutExpired:
        process.kill()


def ready(process, discovery):
    """Waits until the host answers its health route on the new discovery file."""
    deadline = time.monotonic() + 60
    error = None
    while time.monotonic() < deadline:
        try:
            answer = Host(discovery, timeout=2).call("GET", "/v1/health", owner=False)
            if answer.get("status") == "ok":
                return
            error = f"unexpected health answer: {answer}"
        except (OSError, ValueError, Refused, json.JSONDecodeError) as caught:
            error = caught
        if process.poll() is not None:
            raise RuntimeError(f"the host exited with status {process.returncode}: {error}")
        time.sleep(0.1)
    raise RuntimeError(f"the host did not become ready: {error}")


def check(binary, scratch, evidence):
    """Takes every journey, across one restart."""
    with serve() as endpoint, (evidence / "calls.jsonl").open("w", encoding="utf-8") as calls:
        host = Host(scratch / "runtime" / "connection.json", timeout=60, log=calls)
        journeys = [(journey.__name__, journey(host, endpoint)) for journey in JOURNEYS]
        with (evidence / "host.log").open("ab") as log:
            for half in ("driven", "kept over a restart"):
                with running(binary, scratch, log):
                    for name, journey in journeys:
                        try:
                            next(journey, None)
                        except Exception as error:
                            raise RuntimeError(f"{name}: {error}") from error
                        print(f"{name}: {half}", flush=True)


def keep(binary, scratch, evidence):
    """Keeps the host open for `connect.py`."""
    with (evidence / "host.log").open("ab") as log:
        command = "restart"
        while command == "restart":
            with running(binary, scratch, log):
                print(f"READY {scratch / 'runtime' / 'connection.json'}", flush=True)
                command = input("restart or quit: ").strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("check", "run"))
    parser.add_argument("name", help="a new name for this run")
    args = parser.parse_args()
    directory = RUNS / args.name
    if directory.parent != RUNS or directory.exists():
        parser.error("the name must be one unused folder name")
    evidence, scratch = directory / "evidence", directory / "scratch"
    evidence.mkdir(parents=True)
    scratch.mkdir()
    try:
        drive = check if args.command == "check" else keep
        drive(build(scratch), scratch, evidence)
    except (EOFError, KeyboardInterrupt):
        pass
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(f"{error}\nThe calls and the host's log are in {evidence}")
    finally:
        shutil.rmtree(scratch)
    print(f"Evidence: {evidence}")


if __name__ == "__main__":
    # A Windows console is not UTF-8 unless it is told so.
    sys.stdout.reconfigure(encoding="utf-8")
    main()
