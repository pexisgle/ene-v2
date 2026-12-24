"""What a person can do with a host, driven through the calls the desktop makes.

A journey is a generator. It yields once, where the host is restarted, and goes on
to prove what was kept. The features/ pages say what each one stands for.
"""

from connect import Refused


COMPANION = "ene"
WORDS = "Reply with the word apricot."
MODEL = {"role": "ROLE_DIALOGUE", "connectionId": "verify-provider", "model": "fixture"}


def expect(held, what):
    if not held:
        raise AssertionError(what)


def state(host):
    """The whole state, which a subscription begins with."""
    with host.subscribe() as events:
        return next(events)["snapshot"], next(events)["settings"]


def snapshot(host):
    return state(host)[0]


def settings(host):
    return state(host)[1]


def companion(host):
    return next(one for one in snapshot(host)["companions"] if one["id"] == COMPANION)


def history(host):
    request = {"companionId": COMPANION, "limit": 10}
    return host.call("ChatService/GetHistory", request).get("messages", [])


def say(host, message_id):
    """Sends the words, and answers every event of the turn up to its end."""
    with host.subscribe() as events:
        next(events), next(events)
        request = {"messageId": message_id, "companionId": COMPANION, "text": WORDS}
        host.call("ChatService/Send", request)
        seen = []
        for event in events:
            seen.append(event)
            if event.get("turn", {}).get("outcome", "OUTCOME_RUNNING") != "OUTCOME_RUNNING":
                return seen
    raise AssertionError("the stream ended before the turn did")


def connection(host, _endpoint):
    try:
        host.call("ChatService/GetHistory", owner=False)
    except Refused as refused:
        expect(refused.status == 401, f"a stranger got HTTP {refused.status}")
    else:
        raise AssertionError("a stranger was answered")
    before = snapshot(host)
    expect(before["hostVersion"], "the snapshot names no version")
    yield
    after = snapshot(host)
    expect(after["hostVersion"] == before["hostVersion"], "another version came back")


def no_model(host, _endpoint):
    seen = say(host, "verify-no-model")
    turn = seen[-1]["turn"]
    expect(turn["outcome"] == "OUTCOME_FAILED", f"the turn ended as {turn['outcome']}")
    failure = turn["failure"]
    expect(failure.get("reason") == "ERROR_REASON_MODEL_UNASSIGNED", f"the person was told {failure}")
    expect(failure.get("retractedText") == WORDS, "the words did not come back")
    expect(not history(host), "a message nothing answered stayed")
    yield


def provider(host, endpoint):
    connection = {
        "id": MODEL["connectionId"],
        "name": "Verification provider",
        "enabled": True,
        "model": {"adapter": "openai-compatible", "endpoint": endpoint},
    }
    host.call("SettingsService/PutConnection", {"connection": connection})
    wanted = {"connectionId": connection["id"], "role": MODEL["role"]}
    listed = host.call("ProviderService/ListModels", wanted)
    expect(MODEL["model"] in [model["id"] for model in listed["models"]], "the model is not listed")
    host.call("SettingsService/Probe", {"model": MODEL})
    checked = settings(host)["lastChecks"]
    expect(checked and "failure" not in checked[0], f"the probe left {checked}")
    host.call("SettingsService/PutAssignments", {"models": [MODEL]})
    yield
    kept = settings(host)
    expect(connection["id"] in [one["id"] for one in kept["connections"]], "the connection was lost")
    expect(kept["assignments"]["models"] == [MODEL], "the assignment was lost")


def conversation(host, _endpoint):
    seen = say(host, "verify-conversation")
    expect(seen[-1]["turn"]["outcome"] == "OUTCOME_COMPLETED", "the turn did not complete")
    kept = history(host)
    said = [(message["role"], message["text"]) for message in kept]
    expect(said == [("ROLE_USER", WORDS), ("ROLE_ASSISTANT", "apricot")], f"history reads {said}")
    host.call(
        "ChatService/Send",
        {"messageId": "verify-conversation", "companionId": COMPANION, "text": WORDS},
    )
    expect(history(host) == kept, "a message sent twice was taken twice")
    yield
    expect(history(host) == kept, "the conversation changed over the restart")


def profile(host, _endpoint):
    before = companion(host)
    saved = host.call("HostService/PutCompanion", {**before, "name": "Verification companion"})
    expect(int(saved["revision"]) > int(before["revision"]), "the revision stood still")
    try:
        host.call("HostService/PutCompanion", {**before, "name": "Overwritten"})
    except Refused:
        pass
    else:
        raise AssertionError("an edit of an older revision overwrote a newer one")
    yield
    expect(companion(host) == saved, "the edit was lost")


def policy(host, _endpoint):
    before = settings(host).get("policy", {})
    saved = host.call("SettingsService/PutPolicy", {**before, "text": "Ask before writing files."})
    yield
    expect(settings(host)["policy"] == saved, "the policy was lost")


# In the order a new owner meets them: each starts from what the earlier ones left.
JOURNEYS = [connection, no_model, provider, conversation, profile, policy]
