#!/usr/bin/env python3
# /// script
# requires-python = ">=3.11"
# dependencies = ["websockets>=13"]
# ///
"""Call a scratch host over its HTTP `/v1/*` API, or watch its Control WS.

By hand: `uv run connect.py GET /v1/history?companion_id=ene` or
`uv run connect.py watch --events 3`. The discovery file is read again for
every call, because each start of the host rewrites it.
"""

import argparse
from contextlib import closing, contextmanager
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import sys
from urllib.parse import urlsplit

from websockets.sync.client import connect as ws_connect


class Refused(Exception):
    """An answer that is not the one a call asks for."""

    def __init__(self, status, detail):
        super().__init__(f"HTTP {status}: {detail}")
        self.status = status


# Keys whose values are credentials, and never written to the evidence log.
SECRET_KEYS = {"token", "secret", "api_key"}


def scrub(value):
    """A JSON value with every credential replaced by a marker."""
    if isinstance(value, dict):
        return {
            key: ("<redacted>" if key in SECRET_KEYS else scrub(one))
            for key, one in value.items()
        }
    if isinstance(value, list):
        return [scrub(one) for one in value]
    return value


class Host:
    """The host a `connection.json` discovery file points at.

    The file is read again for every call, because each start of a host changes
    its port and its owner token. What was asked and answered goes to `log`,
    scrubbed of credentials.
    """

    def __init__(self, discovery, timeout=10, log=None):
        self.discovery = Path(discovery)
        self.timeout = timeout
        self.log = log

    def call(self, verb, path, body=None, owner=True, headers=None):
        """One HTTP call. `owner=False` sends no token; `headers` adds own."""
        discovery = self._discovery()
        address = urlsplit(discovery["endpoint"])
        sent = dict(headers or {})
        if body is not None:
            sent["Content-Type"] = "application/json"
        if owner:
            sent["Authorization"] = f"Bearer {discovery['token']}"
        payload = json.dumps(body).encode() if body is not None else None
        client = HTTPConnection(address.hostname, address.port, timeout=self.timeout)
        with closing(client):
            client.request(verb, path, payload, sent)
            with client.getresponse() as response:
                text = response.read().decode(errors="replace")
                if not 200 <= response.status < 300:
                    raise Refused(response.status, text)
                answer = json.loads(text) if text.strip() else None
        self._record(f"{verb} {path}", body, answer)
        return answer

    @contextmanager
    def control(self, label="verify-ene-host"):
        """The Control WS: says hello as a presence, then yields its frames.

        The frames begin with `welcome`, then `state.snapshot` and
        `state.settings`.
        """
        discovery = self._discovery()
        address = urlsplit(discovery["endpoint"])
        scheme = "wss" if address.scheme == "https" else "ws"
        url = f"{scheme}://{address.hostname}:{address.port}/v1/ws/control"
        hello = {
            "v": 1,
            "type": "hello",
            "payload": {
                "auth": {"token": discovery["token"]},
                "client_id": discovery["client_id"],
                "label": label,
                "presence": {},
            },
        }
        with ws_connect(url, open_timeout=self.timeout) as socket:
            socket.send(json.dumps(hello))
            yield self._frames(socket)

    def _discovery(self):
        discovery = json.loads(self.discovery.read_bytes())
        if urlsplit(discovery["endpoint"]).hostname != "127.0.0.1":
            raise ValueError("only a scratch host on this machine is driven")
        return discovery

    def _frames(self, socket):
        while True:
            frame = json.loads(socket.recv(timeout=self.timeout))
            self._record("frame", None, frame)
            yield frame

    def _record(self, what, request, answer):
        if self.log:
            line = {"call": what, "request": scrub(request), "answer": scrub(answer)}
            self.log.write(json.dumps(line, ensure_ascii=False) + "\n")
            self.log.flush()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("verb", help="an HTTP verb, or 'watch' for the Control WS")
    parser.add_argument("path", nargs="?", help="such as /v1/history?companion_id=ene")
    parser.add_argument("body", nargs="?", help="a JSON body, or @file")
    parser.add_argument("--connection", default=os.environ.get("ENE_HOST_CONNECTION"))
    parser.add_argument("--events", type=int, default=3, help="with watch: frames to read")
    args = parser.parse_args()
    if not args.connection:
        parser.error("set ENE_HOST_CONNECTION or pass --connection")
    host = Host(args.connection)
    show = lambda answer: print(json.dumps(answer, ensure_ascii=False, indent=2), flush=True)
    try:
        if args.verb == "watch":
            with host.control() as frames:
                for _, frame in zip(range(args.events), frames):
                    show(frame)
        else:
            if not args.path:
                parser.error("an HTTP call needs a path")
            body = None
            if args.body:
                text = args.body
                body = json.loads(
                    Path(text[1:]).read_bytes() if text.startswith("@") else text
                )
            show(host.call(args.verb.upper(), args.path, body))
    except (Refused, OSError, ValueError) as error:
        sys.exit(f"{args.verb} {args.path or ''}: {error}")


if __name__ == "__main__":
    # A Windows console is not UTF-8 unless it is told so.
    sys.stdout.reconfigure(encoding="utf-8")
    main()
