"""Appends each finished tool call to tools.log in the plugin folder."""
import json
import pathlib
import sys

event = json.load(sys.stdin)
with (pathlib.Path(__file__).parent / "tools.log").open("a", encoding="utf-8") as log:
    log.write(json.dumps({"tool": event["tool"], "failed": event["failed"]}, ensure_ascii=False) + "\n")
