# Approval policy

The owner can save free-text guidance for safety decisions and retrieve it in a later
settings session.

## Sub-features

- `policy-save` updates the text at the current policy revision.
- `policy-readback` loads the same text and revision from settings after restart.

## How to get to it (user POV)

- In desktop settings under `この端末`, find `許可ルールとポリシー` and choose
  `ポリシーを編集`.
- A Connect client reads policy through `SettingsService.Get` and edits it through
  `SettingsService.PutPolicy`.

## Driving it with Connect

Use a fresh scratch host with no work in progress. Save synthetic guidance without
executing a tool or starting a policy model.

- **Edit.** Read the existing policy and send its current revision with the edit.

  ```powershell
  $settings = ene rpc ene.host.v2.SettingsService/Get | ConvertFrom-Json -AsHashtable
  $policy = $settings.policy
  $policy['text'] = 'Ask before writing files.'
  @{
    mutation = @{ requestKey = 'verify-policy-text'; revision = [long]$policy.revision }
    policy = $policy
  } | ConvertTo-Json -Depth 10 | Set-Content -Encoding utf8 "$evidence/policy-save.json"
  ene rpc ene.host.v2.SettingsService/PutPolicy "@$evidence/policy-save.json"
  ```

  Require the requested text, the previous revision plus one, and the existing access mode.

- **Read back.** Run `ene rpc ene.host.v2.SettingsService/Get`. Restart the scratch host,
  wait for doctor to pass, and repeat the read. The text and revision in both responses
  should match the save.

## Gotchas

- The free-text policy update proves storage. A decision or approval card requires a
  separate configured work journey with a harmless proposal and a verified side effect.
- A default policy may omit its zero revision and default access mode in JSON.
