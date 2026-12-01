# Approval policy

The owner can save free-text guidance and a list of operations that always require
confirmation. Both settings are available after restart.

## Sub-features

- `policy-save` updates the text and always-confirm list at the current policy revision.
- `policy-readback` loads the saved policy after restart.

## How to get to it (user POV)

- In desktop settings under `この端末`, find `許可ルールとポリシー` and choose
  `ポリシーを編集`. The form has `自由文ポリシー` and
  `毎回確認する操作名（カンマ区切り）` fields.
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
  $policy['alwaysConfirm'] = @('work.write')
  @{
    mutation = @{ requestKey = 'verify-policy-text'; revision = [long]$policy.revision }
    policy = $policy
  } | ConvertTo-Json -Depth 10 | Set-Content -Encoding utf8 "$evidence/policy-save.json"
  ene rpc ene.host.v2.SettingsService/PutPolicy "@$evidence/policy-save.json"
  ```

  Require the requested text and operation, the previous revision plus one, and the existing access mode.

- **Read back.** Run `ene rpc ene.host.v2.SettingsService/Get`. Restart the scratch host,
  wait for doctor to pass, and repeat the read. Compare the returned policy to the save.

## Gotchas

- The free-text policy update proves storage. A decision or approval card requires a
  separate configured work journey with a harmless proposal and a verified side effect.
- A default policy may omit its zero revision and default access mode in JSON.
