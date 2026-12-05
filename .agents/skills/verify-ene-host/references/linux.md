# Verify ene-host on Linux

Use Bash, Python 3.9 or newer, and `jq`. From the checkout root, start
`python3 .agents/skills/verify-ene-host/scripts/host.py run smoke` in a dedicated
terminal. Replace `smoke` with a fresh run ID and use that ID throughout.
If you use Nix, enter `nix develop` in each terminal.

## Connect and capture the initial state

Use a dedicated Bash shell for the drive. The shell exits if a command fails.
Check the files in `evidence/` if a step fails. Run doctor before the first drive,
after any unexpected failure, and after restart.

```bash
set -e
scripts=.agents/skills/verify-ene-host/scripts
run=target/verify-ene-host/runs/smoke
scratch="$run/scratch"
evidence="$run/evidence"
export ENE_HOST_CONNECTION="$scratch/runtime/connection.json"
ns=ene.host.v2
ene() { python3 "$scripts/connect.py" "$@"; }
capture() {
    local name=$1 rc=0
    shift
    printf '%q ' ene "$@" > "$evidence/$name.status"
    printf '\n' >> "$evidence/$name.status"
    ene "$@" > "$evidence/$name.json" 2>> "$evidence/$name.status" || rc=$?
    printf 'exit %s\n' "$rc" >> "$evidence/$name.status"
    return "$rc"
}
snapshot() { capture "$1" rpc "$ns.HostService/GetSnapshot"; }
history() { capture "$1" rpc "$ns.ChatService/GetHistory" '{"companionId":"ene","limit":10}'; }

python3 "$scripts/host.py" doctor "${run##*/}" > "$evidence/doctor-before.txt"
snapshot connection-before
capture connection-initial stream "$ns.HostService/Subscribe" '{}' --count 1
jq -e --slurpfile initial "$evidence/connection-initial.json" '
    .cursor.epoch == $initial[0].snapshot.cursor.epoch and
    ($initial[0].snapshot.companions | any(.id == "ene"))
' "$evidence/connection-before.json"
jq '{after: .cursor}' "$evidence/connection-before.json" > "$evidence/connection-resume-request.json"
```

## Send a message before configuring a model

Run this on the idle host before opening the desktop or assigning a dialogue model.
The notice carries the companion ID. The message and failed turn also carry the receipt ID.

```bash
snapshot chat-no-model-before
jq '{after: .cursor}' "$evidence/chat-no-model-before.json" > "$evidence/chat-no-model-cursor.json"
prompt='Reply with the word apricot.'
jq -n --arg text "$prompt" '{mutation:{requestKey:"verify-no-model"},companionId:"ene",text:$text}' > "$evidence/chat-no-model-request.json"
capture chat-no-model-receipt rpc "$ns.ChatService/Send" "@$evidence/chat-no-model-request.json"
capture chat-no-model-events stream "$ns.HostService/Subscribe" "@$evidence/chat-no-model-cursor.json" --count 3
turn=$(jq -er '.id' "$evidence/chat-no-model-receipt.json")
jq -es --arg turn "$turn" --arg text "$prompt" '
    .[0].message |
    .companionId == "ene" and .turnId == $turn and .role == "ROLE_USER" and .text == $text
' "$evidence/chat-no-model-events.json"
jq -es --arg turn "$turn" '
    .[1].notice.companionId == "ene" and
    .[1].notice.text == "対話モデルを設定してください。" and
    (.[2].turn | .companionId == "ene" and .turnId == $turn and .outcome == "OUTCOME_FAILED")
' "$evidence/chat-no-model-events.json"
history chat-no-model-history
jq -e --arg turn "$turn" '.messages | any(.turnId == $turn and .role == "ROLE_USER")' "$evidence/chat-no-model-history.json"
```

## Configure the fixture and send a second message

In another terminal, run `python3 .agents/skills/verify-ene-host/scripts/model_fixture.py`.
Use the URL printed by the fixture for `endpoint` below.

```bash
endpoint=http://127.0.0.1:12345/v1
jq -n --arg endpoint "$endpoint" '{
    mutation:{requestKey:"verify-provider-add",revision:"0"},
    connection:{id:"verify-provider",kind:"PROVIDER_KIND_PLUGIN",
        pluginId:"openai-compatible",entrypoint:"models",
        name:"Verification Provider",endpoint:$endpoint,enabled:true}
}' > "$evidence/provider-add-request.json"
capture provider-add rpc "$ns.SettingsService/PutConnection" "@$evidence/provider-add-request.json"
capture provider-models rpc "$ns.SettingsService/Models" '{"id":"verify-provider"}'
jq -e '.ids | index("fixture") != null' "$evidence/provider-models.json"

selection='{"role":"ROLE_DIALOGUE","connectionId":"verify-provider","model":"fixture"}'
jq -n --argjson model "$selection" '{connectionId:$model.connectionId,model:$model}' > "$evidence/provider-probe-request.json"
capture provider-probe rpc "$ns.SettingsService/Probe" "@$evidence/provider-probe-request.json"
jq -e '.status == "STATUS_OK" and .connectionId == "verify-provider"' "$evidence/provider-probe.json"
capture provider-readback rpc "$ns.SettingsService/Get"
jq -e --slurpfile probe "$evidence/provider-probe.json" '
    (.connections | any(.id == "verify-provider" and .enabled)) and
    (.lastChecks | any(. == $probe[0]))
' "$evidence/provider-readback.json"

snapshot provider-before-assignment
jq --argjson model "$selection" '.companions[] | select(.id == "ene") | {
    mutation:{requestKey:"verify-provider-assign",revision:(.revision // "0")},
    companion:(. + {models:[$model]})
}' "$evidence/provider-before-assignment.json" > "$evidence/provider-assign-request.json"
capture provider-assign rpc "$ns.HostService/PutCompanion" "@$evidence/provider-assign-request.json"
snapshot provider-assignment
jq -e --argjson model "$selection" '.companions[] | select(.id == "ene") | .models | any(. == $model)' "$evidence/provider-assignment.json"

jq '{after: .cursor}' "$evidence/provider-assignment.json" > "$evidence/chat-cursor.json"
jq -n --arg text "$prompt" '{mutation:{requestKey:"verify-dialogue"},companionId:"ene",text:$text}' > "$evidence/chat-send-request.json"
capture chat-receipt rpc "$ns.ChatService/Send" "@$evidence/chat-send-request.json"
turn=$(jq -er '.id' "$evidence/chat-receipt.json")
```

Read the five events from the cursor saved before the send. Check that the reply
deltas for the received turn produce `apricot` and that the turn completed.
Then read the saved messages for the same turn.

```bash
capture chat-events stream "$ns.HostService/Subscribe" "@$evidence/chat-cursor.json" --count 5
jq -es --arg turn "$turn" '
    ([.[].delta | select(.companionId == "ene" and .turnId == $turn) | .text] | join("")) == "apricot" and
    any(.[].turn; .companionId == "ene" and .turnId == $turn and .outcome == "OUTCOME_COMPLETED")
' "$evidence/chat-events.json"
history chat-before-restart
jq -e --arg turn "$turn" --arg text "$prompt" '
    [.messages[] | select(.turnId == $turn)] |
    any(.role == "ROLE_USER" and .text == $text) and
    any(.role == "ROLE_ASSISTANT" and .text == "apricot")
' "$evidence/chat-before-restart.json"
```

Stop the model fixture with Ctrl+C once the reply is saved.

## Save and replay a companion edit

Use the current companion revision and send exactly the same request twice.

```bash
snapshot companion-before
jq '.companions[] | select(.id == "ene") | {
    mutation:{requestKey:"verify-companion-rename",revision:(.revision // "0")},
    companion:(. + {name:"Verification Companion"})
}' "$evidence/companion-before.json" > "$evidence/companion-rename-request.json"
capture companion-saved rpc "$ns.HostService/PutCompanion" "@$evidence/companion-rename-request.json"
capture companion-retry rpc "$ns.HostService/PutCompanion" "@$evidence/companion-rename-request.json"
diff -u "$evidence/companion-saved.json" "$evidence/companion-retry.json"
jq -e --slurpfile before "$evidence/companion-rename-request.json" '
    .name == "Verification Companion" and .id == "ene" and
    .characterId == $before[0].companion.characterId and
    (.revision | tonumber) > ($before[0].mutation.revision | tonumber)
' "$evidence/companion-saved.json"
```

## Save an approval policy

Use synthetic guidance and an always-confirm operation name. This drive saves settings
without executing the operation.

```bash
capture policy-before rpc "$ns.SettingsService/Get"
jq '.policy as $p | {
    mutation:{requestKey:"verify-policy-text",revision:($p.revision // "0")},
    policy:($p + {text:"Ask before writing files.",alwaysConfirm:["work.write"]})
}' "$evidence/policy-before.json" > "$evidence/policy-save-request.json"
capture policy-save rpc "$ns.SettingsService/PutPolicy" "@$evidence/policy-save-request.json"
capture policy-readback rpc "$ns.SettingsService/Get"
jq -e --slurpfile before "$evidence/policy-before.json" --slurpfile saved "$evidence/policy-save.json" '
    .policy == $saved[0] and .policy.text == "Ask before writing files." and
    .policy.alwaysConfirm == ["work.write"] and
    (.policy.fullAccess // false) == ($before[0].policy.fullAccess // false) and
    (.policy.revision | tonumber) == (($before[0].policy.revision // "0" | tonumber) + 1)
' "$evidence/policy-readback.json"
```

## Restart and read back state

Enter `restart` in the launch terminal and wait for a new `READY`.

```bash
python3 "$scripts/host.py" doctor "${run##*/}" > "$evidence/doctor-after.txt"
capture connection-resumed stream "$ns.HostService/Subscribe" "@$evidence/connection-resume-request.json" --count 1
jq -e --slurpfile before "$evidence/connection-before.json" '
    .snapshot.cursor.epoch != $before[0].cursor.epoch and
    (.snapshot.companions | any(.id == "ene"))
' "$evidence/connection-resumed.json"
snapshot companion-after-restart
jq -e --slurpfile saved "$evidence/companion-saved.json" '.companions | any(. == $saved[0])' "$evidence/companion-after-restart.json"
capture policy-after-restart rpc "$ns.SettingsService/Get"
jq -e --slurpfile saved "$evidence/policy-save.json" '.policy == $saved[0]' "$evidence/policy-after-restart.json"
history chat-after-restart
jq -e --slurpfile before "$evidence/chat-before-restart.json" '.messages == $before[0].messages' "$evidence/chat-after-restart.json"
```

## Rename from the Linux desktop

Run the desktop from the same checkout and build environment in a separate terminal.
Use the scratch and connection paths from the drive terminal.

```bash
scratch=target/verify-ene-host/runs/smoke/scratch
mkdir -p "$scratch/workspace"
export ENE_DESKTOP_WORKSPACE="$(realpath "$scratch/workspace")"
cargo run --locked -p ene-client -- --connect-only --connection "$scratch/runtime/connection.json" --config-dir "$scratch/desktop" --open-settings
```

Capture a baseline with `snapshot companion-before-desktop` in the drive terminal.
In Settings, open `コンパニオン` and choose `編集` on the companion row above
`追加`. Change `名前` to `Verification Desktop` and set `表示サイズ` to `110`.
Scroll to `確定` and save. Reopen the form and save a screenshot of the values in
`evidence/`. If a Wayland window capture fails, capture the composited output and
crop the image to the scratch Settings window.

Capture `snapshot companion-after-desktop`. Require the same companion ID and
character ID, the new name, `avatarOverride.sizePercent` of `110`, and a revision
greater than the baseline.

Quit the scratch desktop when the name is verified. If your desktop has a
StatusNotifierItem host, use `ene を終了` in the tray. You can also close the
scratch conversation window. Run doctor to confirm the separately launched host
survived the client exit.

To verify the desktop edit survives a restart, enter `restart` and wait for a new
`READY`. Run doctor, then use `snapshot companion-desktop-after-restart` and compare
the record for `ene` with `companion-after-desktop.json`.

## Clean up

Enter `quit` in the host terminal.
Check that `scratch/` is gone and the files in `evidence/` are still present.
