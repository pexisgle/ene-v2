#!/usr/bin/env python3
"""Call the scratch host over Connect. Supply request JSON or @file."""

import argparse
from contextlib import contextmanager
from http.client import HTTPConnection, HTTPException
import json
import os
from pathlib import Path
import struct
import sys
from urllib.parse import urlsplit


SNAPSHOT = "ene.host.v2.HostService/GetSnapshot"


def connection(path):
    value = json.loads(Path(path).read_bytes())
    parts = urlsplit(value["endpoint"])
    if (parts.scheme, parts.hostname, parts.path) != ("http", "127.0.0.1", "/rpc") or not parts.port:
        raise ValueError("expected a scratch host on http://127.0.0.1:<port>/rpc")
    return parts.hostname, parts.port, parts.path, value["token"]


@contextmanager
def open_call(target, method, body, timeout, streaming=False, authenticated=True):
    host, port, prefix, token = target
    headers = {
        "Content-Type": "application/connect+json" if streaming else "application/json",
        "Connect-Protocol-Version": "1",
    }
    if authenticated:
        headers["Authorization"] = f"Bearer {token}"
    client = HTTPConnection(host, port, timeout=timeout)
    try:
        client.request("POST", f"{prefix}/{method}", body, headers)
        with client.getresponse() as response:
            yield response
    finally:
        client.close()


def emit(payload):
    if payload:
        sys.stdout.buffer.write(payload + b"\n")
        sys.stdout.buffer.flush()


def stream(response, count):
    for _ in range(count):
        header = response.read(5)
        if not header:
            return 3
        flags, length = struct.unpack(">BI", header)
        payload = response.read(length)
        if len(payload) != length or flags not in (0, 2):
            raise ValueError("invalid Connect envelope")
        if flags == 2:
            if "error" in json.loads(payload):
                emit(payload)
                return 1
            return 3
        emit(payload)
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    for command in ("rpc", "stream"):
        call = sub.add_parser(command)
        call.add_argument("method", help="full service and method, e.g. " + SNAPSHOT)
        call.add_argument("body", nargs="?", default="{}")
        call.add_argument("--connection", default=os.environ.get("ENE_HOST_CONNECTION"))
        call.add_argument("--timeout", type=float, default=10, help="I/O timeout in seconds")
        if command == "stream":
            call.add_argument("--count", type=int, default=1, help="number of data messages")
    args = parser.parse_args()
    streaming = args.command == "stream"
    if not args.connection or "/" not in args.method:
        parser.error("set ENE_HOST_CONNECTION or pass --connection and use SERVICE/Method")
    if args.timeout <= 0 or (streaming and args.count < 1):
        parser.error("--timeout and --count must be positive")
    try:
        body = Path(args.body[1:]).read_bytes() if args.body.startswith("@") else args.body.encode()
        if streaming:
            body = struct.pack(">BI", 0, len(body)) + body
        with open_call(connection(args.connection), args.method, body, args.timeout, streaming) as response:
            print(f"HTTP {response.status}", file=sys.stderr, flush=True)
            if streaming and response.status == 200:
                return stream(response, args.count)
            emit(response.read())
            return 0 if response.status == 200 else 1
    except TimeoutError:
        print("response timed out", file=sys.stderr)
        return 3 if streaming else 2
    except (OSError, HTTPException, KeyError, ValueError, struct.error) as error:
        print(f"error: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
