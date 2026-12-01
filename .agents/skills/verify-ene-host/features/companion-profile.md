# Companion profile

Renaming a companion changes its display name while keeping the same companion ID and
character. The name remains after the host restarts.

## Sub-features

- `companion-rename` saves a display name using the current revision. The desktop can also save an avatar size override in the same edit.
- `companion-retry` replays an identical request without a second revision change.
- `companion-persist` reads the renamed companion from a restarted host.

## How to get to it (user POV)

- From the desktop tray, choose `設定を開く`, then `コンパニオン` and `編集` on the
  companion row. Edit `名前` and choose `確定`. The same form has a `表示サイズ` field.
- A Connect client edits the companion through `HostService.PutCompanion` and reads
  it back through `HostService.GetSnapshot`.

## Driving it with Connect and Desktop

Start with the default companion `ene` on a fresh scratch host and a passing doctor.

- **Rename and replay.** Read the baseline, save the edit, and retry the same request.

  ```powershell
  ene rpc ene.host.v2.HostService/GetSnapshot > "$evidence/companion-before.json"
  if ($LASTEXITCODE -ne 0) { throw 'Initial companion snapshot failed' }
  $before = Get-Content "$evidence/companion-before.json" -Raw | ConvertFrom-Json -AsHashtable
  $companion = $before.companions | Where-Object id -eq ene
  if (!$companion -or $companion.name -eq 'Verification Companion') { throw 'Expected the fresh seed companion' }
  $companion.name = 'Verification Companion'
  @{
    mutation = @{ requestKey = 'verify-companion-rename'; revision = $companion.revision }
    companion = $companion
  } | ConvertTo-Json -Depth 10 | Set-Content -Encoding utf8 "$evidence/companion-rename.json"
  foreach ($step in @('saved', 'retry')) {
    ene rpc ene.host.v2.HostService/PutCompanion "@$evidence/companion-rename.json" > "$evidence/companion-$step.json"
    if ($LASTEXITCODE -ne 0) { throw "PutCompanion $step failed" }
    $result = Get-Content "$evidence/companion-$step.json" -Raw | ConvertFrom-Json
    if ($result.id -ne 'ene' -or $result.characterId -ne $companion.characterId -or
        $result.name -ne $companion.name -or [long]$result.revision -le [long]$companion.revision) {
      throw "Unexpected $step companion"
    }
    if ($step -eq 'saved') { $expectedRevision = [long]$result.revision }
    elseif ([long]$result.revision -ne $expectedRevision) { throw 'Replay changed the revision' }
  }
  ```

- **Read back after restart.** Enter `restart` in the launch terminal. Wait for a new
  `READY` line and run doctor again. In the second terminal, use the same discovery path.

  ```powershell
  ene rpc ene.host.v2.HostService/GetSnapshot > "$evidence/companion-after-restart.json"
  if ($LASTEXITCODE -ne 0) { throw 'Restarted companion snapshot failed' }
  $after = Get-Content "$evidence/companion-after-restart.json" -Raw | ConvertFrom-Json
  $saved = $after.companions | Where-Object id -eq ene
  if (!$saved -or $saved.name -ne $companion.name -or $saved.characterId -ne $companion.characterId -or
      [long]$saved.revision -ne $expectedRevision -or $after.cursor.epoch -eq $before.cursor.epoch) {
    throw 'The renamed companion was not restored from a new host epoch'
  }
  ```

### Driving it with Desktop

Launch a fresh scratch host and the client with [the desktop command](../SKILL.md#launch).
On Linux, follow the [desktop steps](../references/linux.md#rename-from-the-linux-desktop).
Capture the baseline with `ene rpc ene.host.v2.HostService/GetSnapshot`.
In Windows Computer Use, select the ene settings window. In `コンパニオン`, locate
the default `エネ` row and choose `編集`. Use the accessibility tree to distinguish
the companion's `編集` above `追加` from the character's `編集` below it.
Set the `名前` field to `Verification Companion`, scroll the form down until `確定`
is in the window, and choose it. Reopen `編集` and capture the saved value, then run
`ene rpc ene.host.v2.HostService/GetSnapshot` and verify the new name for companion
`ene` and a revision greater than the baseline.

## Gotchas

- Copy the whole companion from the snapshot to preserve model, avatar, and voice settings while renaming through Connect.
- Use the same request key and body only for the retry. A new edit needs the latest revision and a new key.
- Use `restart` to prove persistence. The launcher's `quit` command removes scratch state.
- If the Windows capture is blank, use the accessibility tree and the editable element's
  `set_value` action. Save the tree before confirming and after reopening. Record that
  visual rendering was unverified.
