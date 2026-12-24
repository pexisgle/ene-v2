#!/usr/bin/env python3
"""Call a scratch host over Connect. Supply the request as JSON or as @file."""

import argparse
from contextlib import closing, contextmanager
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import struct
import sys
from urllib.parse import urlsplit


class Refused(Exception):
    """An answer that is not the one a call asks for."""

    def __init__(self, status, detail):
        super().__init__(f"HTTP {status}: {detail}")
        self.status = status


class Host:
    """The host a discovery file points at.

    The file is read again for every call, because each start of a host changes its
    port and its owner token. What was asked and answered goes to `log`, which never
    sees the token.
    """

    def __init__(self, discovery, timeout=10, log=None):
        self.discovery = Path(discovery)
        self.timeout = timeout
        self.log = log

    def call(self, method, request=None, owner=True):
        """One unary call, by `Service/Method`."""
        with self._open(method, json.dumps(request or {}).encode(), "json", owner) as response:
            answer = json.load(response)
        self._record(method, request, answer)
        return answer

    @contextmanager
    def subscribe(self, method="HostService/Subscribe", request=None):
        """The messages of a server stream, one at a time, until the host ends it."""
        body = json.dumps(request or {}).encode()
        body = struct.pack(">BI", 0, len(body)) + body
        with self._open(method, body, "connect+json") as response:
            yield self._messages(method, request, response)

    @contextmanager
    def _open(self, method, body, kind, owner=True):
        discovery = json.loads(self.discovery.read_bytes())
        address = urlsplit(discovery["endpoint"])
        if address.hostname != "127.0.0.1":
            raise ValueError("only a scratch host on this machine is driven")
        headers = {"Content-Type": f"application/{kind}", "Connect-Protocol-Version": "1"}
        if owner:
            headers["Authorization"] = f"Bearer {discovery['token']}"
        client = HTTPConnection(address.hostname, address.port, timeout=self.timeout)
        with closing(client):
            client.request("POST", f"{address.path}/ene.host.v2.{method}", body, headers)
            with client.getresponse() as response:
                if response.status != 200:
                    raise Refused(response.status, response.read().decode(errors="replace"))
                yield response

    def _messages(self, method, request, response):
        while header := response.read(5):
            last, length = struct.unpack(">BI", header)
            message = json.loads(response.read(length))
            if last:
                if "error" in message:
                    raise Refused(200, message["error"])
                return
            self._record(method, request, message)
            yield message

    def _record(self, method, request, answer):
        if self.log:
            line = {"method": method, "request": request, "answer": answer}
            self.log.write(json.dumps(line, ensure_ascii=False) + "\n")
            self.log.flush()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("method", help="such as HostService/Subscribe")
    parser.add_argument("request", nargs="?", default="{}")
    parser.add_argument("--connection", default=os.environ.get("ENE_HOST_CONNECTION"))
    parser.add_argument("--events", type=int, help="read this many messages of a stream")
    args = parser.parse_args()
    if not args.connection:
        parser.error("set ENE_HOST_CONNECTION or pass --connection")
    text = args.request
    request = json.loads(Path(text[1:]).read_bytes() if text.startswith("@") else text)
    host = Host(args.connection)
    show = lambda answer: print(json.dumps(answer, ensure_ascii=False, indent=2), flush=True)
    try:
        if args.events is None:
            show(host.call(args.method, request))
        else:
            with host.subscribe(args.method, request) as messages:
                for _, message in zip(range(args.events), messages):
                    show(message)
    except (Refused, OSError, ValueError) as error:
        sys.exit(f"{args.method}: {error}")


if __name__ == "__main__":
    # A Windows console is not UTF-8 unless it is told so.
    sys.stdout.reconfigure(encoding="utf-8")
    main()
