"""What a person can do with a host, driven through its HTTP API and Control WS.

A journey is a generator. It yields once, where the host is restarted, and goes
on to prove what was kept. docs/api.md says what each call stands for; where
the host answers differently, the journey asserts what the host really does.
"""

from pathlib import Path
import tomllib
from uuid import uuid4

from connect import Refused
from model_fixture import MODEL, REPLY


REPO = Path(__file__).resolve().parents[4]
COMPANION = "ene"
WORDS = "Reply with the word apricot."
CONNECTION = "verify-provider"
RENAMED = "Verification companion"
DEVICE = "verify-phone"
TERMINAL = {"completed", "failed", "stopped"}


def expect(held, what):
    if not held:
        raise AssertionError(what)


def read_until(frames, kind):
    """The next frame of `kind`, answering every frame before it."""
    for frame in frames:
        if frame.get("type") == kind:
            return frame
    raise AssertionError(f"the socket ended before `{kind}`")


def opening(frames):
    """Reads welcome, snapshot and settings off a fresh Control WS."""
    welcome = next(frames)
    expect(welcome.get("type") == "welcome", f"the socket began with {welcome.get('type')}")
    snapshot = next(frames)
    expect(snapshot.get("type") == "state.snapshot",
           f"no snapshot followed the welcome: {snapshot.get('type')}")
    settings = read_until(frames, "state.settings")
    return snapshot["payload"], settings["payload"]


def snapshot_of(host):
    with host.control() as frames:
        return opening(frames)[0]


def settings_of(host):
    with host.control() as frames:
        return opening(frames)[1]


def companion_of(host):
    return next(one for one in snapshot_of(host)["companions"]
                if one["companion_id"] == COMPANION)


def history(host):
    answer = host.call("GET", f"/v1/history?companion_id={COMPANION}&limit=50")
    return answer["messages"]


def say(host, utterance_id):
    host.call("POST", "/v1/chat/send",
              {"utterance_id": utterance_id, "companion_id": COMPANION, "text": WORDS})


def turn(host, frames, utterance_id):
    """Sends the words, and answers the turn they started as the WS reports it."""
    say(host, utterance_id)
    messages = []
    for frame in frames:
        if frame.get("type") == "chat.message":
            messages.append(frame["payload"])
        if frame.get("type") == "turn.state":
            state = frame["payload"]
            if (state.get("origin_utterance_id") == utterance_id
                    and state["phase"] in TERMINAL):
                return state, messages
    raise AssertionError("the socket ended before the turn did")


def bundled_profile():
    """The profile the host seeded the companion with, from its character file."""
    text = (REPO / "assets" / "characters" / COMPANION / "character.toml").read_text(
        encoding="utf-8")
    return tomllib.loads(text)["profile"]


def connection(host, _endpoint):
    try:
        host.call("GET", "/v1/clients", owner=False)
    except Refused as refused:
        expect(refused.status == 401, f"a stranger got HTTP {refused.status}")
    else:
        raise AssertionError("a stranger was answered")
    snapshot = snapshot_of(host)
    expect(any(one["companion_id"] == COMPANION for one in snapshot["companions"]),
           "the snapshot names no companion")
    yield
    snapshot = snapshot_of(host)
    expect(any(one["companion_id"] == COMPANION for one in snapshot["companions"]),
           "the snapshot after the restart names no companion")


def no_model(host, _endpoint):
    with host.control() as frames:
        opening(frames)
        state, _ = turn(host, frames, str(uuid4()))
        expect(state["phase"] == "failed", f"the turn ended as {state['phase']}")
        failure = state.get("failure") or {}
        expect(failure.get("reason") == "unavailable", f"the person was told {failure}")
        expect(failure.get("retracted_text") == WORDS, "the words did not come back")
    expect(not history(host), "a message nothing answered stayed")
    yield


def provider(host, endpoint):
    host.call("PUT", f"/v1/connections/{CONNECTION}", {
        "display_name": "Verification provider",
        "provider": "ene.providers",
        "settings": {"adapter": "openai_compatible", "endpoint": endpoint},
        "revision": 0,
    })
    listed = host.call("GET", f"/v1/providers/{CONNECTION}/models")
    expect(MODEL in [one["id"] for one in listed["models"]], "the model is not listed")
    checked = host.call("POST", f"/v1/connections/{CONNECTION}/probe")
    expect(checked.get("ok") is True, f"the probe left {checked}")
    host.call("PUT", "/v1/models/assignments", {"assignments": [{
        "slot": "language", "connection_id": CONNECTION, "model": MODEL,
        "settings": {}, "revision": 0,
    }]})
    yield
    kept = settings_of(host)
    expect(CONNECTION in [one["connection_id"] for one in kept["connections"]],
           "the connection was lost")
    expect(any(one["slot"] == "language" and one["connection_id"] == CONNECTION
               and one["model"] == MODEL for one in kept["model_assignments"]),
           "the assignment was lost")


def conversation(host, _endpoint):
    utterance_id = str(uuid4())
    with host.control() as frames:
        opening(frames)
        state, messages = turn(host, frames, utterance_id)
        expect(state["phase"] == "completed", f"the turn ended as {state['phase']}")
        said = [(one["speaker_kind"], one["text"]) for one in messages]
        expect(("companion", REPLY) in said, f"the reply did not arrive: {said}")
        kept = history(host)
        texts = [(one["speaker_kind"], one["text"]) for one in kept]
        expect(texts == [("user", WORDS), ("companion", REPLY)], f"history reads {texts}")
        say(host, utterance_id)
        expect(history(host) == kept, "a message sent twice was taken twice")
        host.call("POST", f"/v1/companions/{COMPANION}/dismiss")
        try:
            say(host, str(uuid4()))
        except Refused as refused:
            expect(refused.status == 409, f"a resting companion got HTTP {refused.status}")
        else:
            raise AssertionError("a resting companion was spoken to")
        host.call("POST", f"/v1/companions/{COMPANION}/call")
    yield
    say(host, utterance_id)
    expect(history(host) == kept, "the conversation changed over the restart")


def profile(host, _endpoint):
    before = companion_of(host)
    renamed = bundled_profile()
    renamed["name"] = RENAMED
    edit = {"profile": renamed, "revision": before["revision"]}
    host.call("PUT", f"/v1/companions/{COMPANION}", edit)
    saved = companion_of(host)
    expect(saved["name"] == RENAMED, "the rename did not take")
    expect(saved["revision"] > before["revision"], "the revision stood still")
    try:
        host.call("PUT", f"/v1/companions/{COMPANION}", edit)
    except Refused as refused:
        expect(refused.status == 409,
               f"an edit of an older revision got HTTP {refused.status}")
    else:
        raise AssertionError("an edit of an older revision overwrote a newer one")
    yield
    expect(companion_of(host) == saved, "the edit was lost")


def pairing(host, _endpoint):
    created = host.call("POST", "/v1/pairings", {
        "roles": ["presence"], "label": "Verification phone",
    })
    pairing_id, code = created["pairing_id"], created["code"]
    expect(bool(code), "the host answered no invite code")
    listed = host.call("GET", "/v1/pairings")
    waiting = next((one for one in listed["pairings"] if one["pairing_id"] == pairing_id), None)
    expect(waiting is not None and "code" not in waiting,
           f"the waiting invite leaked its code or was missing: {listed}")
    redeemed = host.call("POST", "/v1/pairings/redeem", {
        "code": code, "client_id": DEVICE, "label": "Verification phone",
    }, owner=False)
    token = redeemed.get("token")
    expect(redeemed.get("client_id") == DEVICE and token,
           f"the token was not handed out: {redeemed}")
    try:
        host.call("POST", "/v1/pairings/redeem", {
            "code": code, "client_id": DEVICE, "label": "Verification phone",
        }, owner=False)
    except Refused as refused:
        expect(refused.status == 401,
               f"a reused invite code got HTTP {refused.status}")
    else:
        raise AssertionError("the invite code was redeemed twice")
    device = {"Authorization": f"Bearer {token}"}
    used = host.call("GET", "/v1/clients", owner=False, headers=device)
    expect(any(one["client_id"] == DEVICE for one in used["clients"]),
           "the device token did not work")
    # A remote paired presence cannot disable ene.approval (local authorization only).
    try:
        host.call("PUT", "/v1/plugins/ene.approval",
                  {"enabled": False, "settings": {}, "revision": 0},
                  owner=False, headers=device)
    except Refused as refused:
        expect(refused.status == 403,
               f"remote approval disable got HTTP {refused.status}")
    else:
        raise AssertionError("a remote device disabled ene.approval")
    host.call("DELETE", f"/v1/clients/{DEVICE}")
    try:
        host.call("GET", "/v1/clients", owner=False, headers=device)
    except Refused as refused:
        expect(refused.status == 401, f"a revoked token got HTTP {refused.status}")
    else:
        raise AssertionError("a revoked token still worked")
    yield
    try:
        host.call("GET", "/v1/clients", owner=False, headers=device)
    except Refused as refused:
        expect(refused.status == 401,
               f"a revoked token came back over the restart: HTTP {refused.status}")
    else:
        raise AssertionError("a revoked token worked again after the restart")


def plugin_revision(host, plugin_id):
    listed = host.call("GET", "/v1/plugins")
    entry = next(one for one in listed["plugins"] if one["plugin_id"] == plugin_id)
    return entry["revision"]


def host_settings_and_resources(host, _endpoint):
    before = host.call("GET", "/v1/settings/host")
    expect(before["revision"] == 0, f"fresh host settings had revision {before['revision']}")
    host.call("PUT", "/v1/settings/host", {
        "timezone": "Asia/Tokyo",
        "lan_direct_enabled": False,
        "revision": before["revision"],
    })
    saved = host.call("GET", "/v1/settings/host")
    expect(saved["timezone"] == "Asia/Tokyo" and saved["revision"] == 1,
           f"host settings did not save: {saved}")

    listed = host.call("GET", "/v1/plugins")["plugins"]
    for plugin_id in ("ene.providers", "ene.memory", "ene.approval",
                      "ene.perception", "ene.host-tools"):
        entry = next((one for one in listed if one["plugin_id"] == plugin_id), None)
        expect(entry is not None and entry["enabled"] is True,
               f"bundled plugin {plugin_id} is not enabled: {entry}")

    expect("items" in host.call("GET", "/v1/memories"), "GET /v1/memories missing items")
    expect("entries" in host.call("GET", "/v1/audit"), "GET /v1/audit missing entries")

    mind_before = host.call("GET", f"/v1/mind/{COMPANION}")
    expect(mind_before["revision"] == 0, f"fresh mind had revision {mind_before['revision']}")
    mind_saved = host.call("PUT", f"/v1/mind/{COMPANION}", {
        "emotion": "わくわく",
        "relationship": "確認仲間",
        "base_revision": 0,
    })
    expect(mind_saved["revision"] == 1 and mind_saved["emotion"] == "わくわく",
           f"mind did not save: {mind_saved}")
    try:
        host.call("PUT", f"/v1/mind/{COMPANION}", {"emotion": "stale", "base_revision": 0})
    except Refused as refused:
        expect(refused.status == 409, f"stale mind edit got HTTP {refused.status}")
    else:
        raise AssertionError("stale mind edit succeeded")

    host.call("PUT", "/v1/skills/verify-skill", {
        "description": "確認手順",
        "body": "# Verify\n\nstep 1",
    })
    skill_read = host.call("GET", "/v1/skills/verify-skill")
    expect(skill_read["name"] == "verify-skill" and "step 1" in skill_read["body"],
           f"saved skill did not read back: {skill_read}")

    host.call("PUT", "/v1/schedules/verify-sched", {
        "title": "確認スケジュール",
        "run_at": "0 9 * * 1-5",
        "text": "おはよう",
    })
    scheds = host.call("GET", "/v1/schedules")["entries"]
    expect(any(one["id"] == "verify-sched" for one in scheds),
           f"saved schedule missing: {scheds}")

    # Disabling ene.memory turns off its resource routes with 409 plugin_disabled.
    rev = plugin_revision(host, "ene.memory")
    host.call("PUT", "/v1/plugins/ene.memory",
              {"enabled": False, "settings": {}, "revision": rev})
    for route in ("/v1/memories", "/v1/skills"):
        try:
            host.call("GET", route)
        except Refused as refused:
            expect(refused.status == 409 and "plugin_disabled" in str(refused),
                   f"disabled {route} got {refused}")
        else:
            raise AssertionError(f"disabled {route} succeeded")
    host.call("PUT", "/v1/plugins/ene.memory",
              {"enabled": True, "settings": {}, "revision": rev + 1})
    expect("items" in host.call("GET", "/v1/memories"),
           "re-enabled memory route did not recover")

    yield
    kept = host.call("GET", "/v1/settings/host")
    expect(kept == saved, f"host settings changed over the restart: {kept}")
    kept_mind = host.call("GET", f"/v1/mind/{COMPANION}")
    expect(kept_mind["revision"] == 1 and kept_mind["relationship"] == "確認仲間",
           f"mind changed over the restart: {kept_mind}")
    kept_skill = host.call("GET", "/v1/skills/verify-skill")
    expect(kept_skill["name"] == "verify-skill", f"skill lost over restart: {kept_skill}")
    kept_scheds = host.call("GET", "/v1/schedules")["entries"]
    expect(any(one["id"] == "verify-sched" for one in kept_scheds),
           f"schedule lost over restart: {kept_scheds}")


# In the order a new owner meets them: each starts from what the earlier ones left.
JOURNEYS = [connection, no_model, provider, conversation, profile, pairing,
            host_settings_and_resources]
