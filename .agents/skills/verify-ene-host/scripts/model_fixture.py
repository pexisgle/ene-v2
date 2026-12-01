#!/usr/bin/env python3
"""Serve a disposable OpenAI-compatible model for ene-host verification."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json


MODEL = "fixture"
REPLY = "apricot"


class Handler(BaseHTTPRequestHandler):
    def respond(self, content_type, body):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def respond_json(self, value):
        self.respond("application/json", json.dumps(value).encode())

    def do_GET(self):
        if self.path != "/v1/models":
            self.send_error(404)
            return
        self.respond_json({"object": "list", "data": [{"id": MODEL}]})

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            self.send_error(404)
            return
        try:
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        except (TypeError, ValueError):
            self.send_error(400)
            return
        if not isinstance(request, dict) or request.get("model") != MODEL:
            self.send_error(400, "Expected the fixture model")
            return

        completion = {"id": "fixture-reply", "created": 1, "model": MODEL}
        message = {"role": "assistant", "content": REPLY}
        if request.get("stream"):
            chunk = dict(completion, object="chat.completion.chunk")
            first = dict(chunk, choices=[{"index": 0, "delta": message, "finish_reason": None}])
            last = dict(chunk, choices=[{"index": 0, "delta": {}, "finish_reason": "stop"}])
            body = f"data: {json.dumps(first)}\n\ndata: {json.dumps(last)}\n\ndata: [DONE]\n\n"
            self.respond("text/event-stream", body.encode())
        else:
            choice = {"index": 0, "message": message, "finish_reason": "stop"}
            self.respond_json(dict(completion, object="chat.completion", choices=[choice]))


if __name__ == "__main__":
    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        print(f"http://127.0.0.1:{server.server_port}/v1", flush=True)
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass
