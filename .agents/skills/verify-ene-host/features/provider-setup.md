# Provider and model setup

The owner can add a provider, fetch its available models, verify a specific model, and
assign that model to the companion's dialogue role.

## Sub-features

- `provider-add` saves an enabled OpenAI-compatible connection.
- `provider-list-models` finds the chosen model in the provider's catalog.
- `provider-probe` verifies a dialogue request to the chosen model.
- `provider-assign` saves the dialogue role and reads the assignment back.

## How to get to it (user POV)

- In the desktop's `初期設定`, configure the provider and choose a dialogue model.
- For an existing setup, use `設定を開く` → `接続` → `接続を追加`, then assign the
  model under `接続` → `用途ごとのモデル割り当て`.
- A Connect client uses `SettingsService.PutConnection`, `Models`, and `Probe`, followed
  by `HostService.PutCompanion`.

## Driving it with Connect

Use a fresh scratch host. Set `ENE_VERIFY_MODEL_ENDPOINT` in the drive terminal to the
base URL of a disposable loopback OpenAI-compatible provider and `ENE_VERIFY_MODEL_ID`
to a model it serves. The provider must support both model listing and dialogue with no
credential. Send only synthetic dialogue to it.

- **Add and list.** Save the connection and require the model catalog to contain the
  chosen ID.

  ```powershell
  if ($env:ENE_VERIFY_MODEL_ENDPOINT -notmatch '^http://127\.0\.0\.1:[0-9]+/' -or
      !$env:ENE_VERIFY_MODEL_ID) { throw 'A disposable loopback model endpoint and model ID are required' }
  @{
    mutation = @{ requestKey = 'verify-provider-add'; revision = 0 }
    connection = @{
      id = 'verify-provider'; kind = 'PROVIDER_KIND_OPENAI_COMPATIBLE'
      name = 'Verification Provider'; endpoint = $env:ENE_VERIFY_MODEL_ENDPOINT; enabled = $true
    }
  } | ConvertTo-Json | Set-Content -Encoding utf8 "$evidence/provider-add.json"
  ene rpc ene.host.v2.SettingsService/PutConnection "@$evidence/provider-add.json"
  ene rpc ene.host.v2.SettingsService/Models '{"id":"verify-provider"}'
  ```

- **Probe.** Require a successful dialogue probe for that model.

  ```powershell
  $model = @{ role = 'ROLE_DIALOGUE'; connectionId = 'verify-provider'; model = $env:ENE_VERIFY_MODEL_ID }
  @{ connectionId = 'verify-provider'; model = $model } |
    ConvertTo-Json | Set-Content -Encoding utf8 "$evidence/provider-probe.json"
  ene rpc ene.host.v2.SettingsService/Probe "@$evidence/provider-probe.json" --timeout 60
  ```

  Require `STATUS_OK` and connection ID `verify-provider`. Verify that `ene rpc
  ene.host.v2.SettingsService/Get` lists the enabled connection and the successful check.

- **Assign.** Append the verified model to the fresh companion and read back its roles.

  ```powershell
  $snapshot = ene rpc ene.host.v2.HostService/GetSnapshot | ConvertFrom-Json -AsHashtable
  $companion = $snapshot.companions | Where-Object id -eq ene
  $companion['models'] = @($model)
  @{
    mutation = @{ requestKey = 'verify-provider-assign'; revision = $companion.revision }
    companion = $companion
  } | ConvertTo-Json -Depth 10 | Set-Content -Encoding utf8 "$evidence/provider-assign.json"
  ene rpc ene.host.v2.HostService/PutCompanion "@$evidence/provider-assign.json"
  ene rpc ene.host.v2.HostService/GetSnapshot
  ```

  Require an assignment on `ene` with role `ROLE_DIALOGUE`, connection `verify-provider`,
  and the supplied model ID.

## Gotchas

- The scratch host seeds zero providers. Record a failed precondition if the disposable
  provider is unavailable. Discovery presets alone do not complete this journey.
- A successful model list and a successful probe exercise different provider operations.
- The assignment recipe starts with an empty model list. When testing an existing
  disposable assignment, preserve the other roles and use a new request key.
