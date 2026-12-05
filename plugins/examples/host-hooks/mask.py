"""Replaces e-mail addresses in what the desktop saw before the companion reads it."""
import json
import re
import sys

event = json.load(sys.stdin)
pattern = re.compile(r"[\w.+-]+@[\w-]+\.[\w.-]+")
print(json.dumps({key: pattern.sub("[メール]", event.get(key, "")) for key in ("observation", "interpretation")}))
