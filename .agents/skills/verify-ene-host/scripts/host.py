#!/usr/bin/env python3
"""Build and supervise a disposable ene-host. Enter restart or quit in its terminal."""

import argparse
from contextlib import contextmanager
from http.client import HTTPException
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

from connect import SNAPSHOT, connection, open_call


REPO = Path(__file__).resolve().parents[4]
ROOT = REPO / "target/verify-ene-host"
EXE = "ene-host.exe" if os.name == "nt" else "ene-host"


def doctor(scratch):
    expected = (scratch / "version.txt").read_text().strip()
    target = connection(scratch / "runtime/connection.json")
    with open_call(target, SNAPSHOT, b"{}", timeout=2) as response:
        if response.status != 200:
            raise RuntimeError(f"authenticated snapshot returned HTTP {response.status}")
        snapshot = json.load(response)
    if snapshot.get("hostVersion") != expected or not snapshot.get("cursor", {}).get("epoch"):
        raise RuntimeError("snapshot lacks a valid cursor or differs from the built host version")
    with open_call(target, SNAPSHOT, b"{}", timeout=2, authenticated=False) as response:
        if response.status != 401:
            raise RuntimeError(f"snapshot without the owner token returned HTTP {response.status}")
    return f"READY ene-host {expected} http://{target[0]}:{target[1]}{target[2]}"


@contextmanager
def host(scratch, log, env):
    with subprocess.Popen(
        [
            str(scratch / EXE),
            "--state-dir", str(scratch / "state"),
            "--runtime-dir", str(scratch / "runtime"),
            "--bind", "127.0.0.1:0",
            "--exit-on-stdin-eof",
        ],
        cwd=REPO,
        env=env,
        stdin=subprocess.PIPE,
        stdout=log,
        stderr=subprocess.STDOUT,
        creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
        start_new_session=os.name != "nt",
    ) as process:
        try:
            deadline = time.monotonic() + 30
            failure = "discovery unavailable"
            while process.poll() is None and time.monotonic() < deadline:
                try:
                    ready = doctor(scratch)
                except (OSError, ValueError, HTTPException, KeyError, RuntimeError) as error:
                    failure = str(error)
                    time.sleep(0.1)
                    continue
                print(f"{ready} (PID {process.pid})", flush=True)
                break
            else:
                raise RuntimeError(f"host did not become ready (exit: {process.poll()}): {failure}")
            yield
        finally:
            process.stdin.close()
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                raise RuntimeError("host did not exit after closing stdin")
        if process.returncode:
            raise RuntimeError(f"host exited with status {process.returncode}")


def run(root, directory):
    directory.mkdir(parents=True)
    evidence = directory / "evidence"
    evidence.mkdir()
    scratch = directory / "scratch"
    scratch.mkdir()
    print(f"Run directory: {directory}", flush=True)
    print(f"Evidence: {evidence}", flush=True)
    build_dir = REPO / "target"
    # Strip app overrides so a scratch run cannot inherit a workspace, device grant, or service.
    env = {key: value for key, value in os.environ.items() if not key.startswith("ENE_")}
    env.pop("RUST_LOG", None)
    try:
        subprocess.run(
            ["cargo", "build", "--locked", "-p", "ene-host", "--target-dir", str(build_dir)],
            cwd=REPO,
            check=True,
        )
        # Windows locks the running image. Launch a copy so another run can rebuild.
        binary = shutil.copy2(build_dir / "debug" / EXE, scratch / EXE)
        shutil.copytree(build_dir / "debug" / "plugins", scratch / "plugins")
        version = subprocess.check_output([binary, "--version"], text=True, env=env)
        (scratch / "version.txt").write_text(version.split()[-1] + "\n")
        with (evidence / "host.log").open("ab") as log:
            while True:
                command = None
                with host(scratch, log, env):
                    print("Enter restart or quit. EOF also stops the run.", flush=True)
                    for line in sys.stdin:
                        command = line.strip()
                        if command in ("restart", "quit"):
                            break
                        print("Enter restart or quit.", flush=True)
                if command != "restart":
                    return
    finally:
        if scratch.resolve() != directory / "scratch" or not directory.is_relative_to(root):
            raise RuntimeError(f"scratch path changed; refusing to remove it: {scratch}")
        shutil.rmtree(scratch)
        print(f"Stopped. Evidence remains in {evidence}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("run", "doctor"))
    parser.add_argument("run_id", help="new run name for run, existing run name for doctor")
    args = parser.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]{0,47}", args.run_id):
        parser.error("run_id must be 1–48 letters, digits, underscores or hyphens")
    root = ROOT.resolve()
    directory = root / "runs" / args.run_id
    if not directory.resolve().is_relative_to(REPO) or directory.resolve() != directory:
        parser.error("verification run directory must be inside the checkout without redirects")
    try:
        if args.command == "run":
            run(root, directory)
        else:
            print(doctor(directory / "scratch"))
    except KeyboardInterrupt:
        return 130
    except (OSError, ValueError, HTTPException, KeyError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"{args.command}: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
