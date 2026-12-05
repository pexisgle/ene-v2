# Connection and synchronization

Clients can load the current host state, receive events, and refresh the state when a host
restart invalidates their last cursor.

## Sub-features

- `connect-owner` authenticates discovery and checks that requests without the Owner token receive HTTP 401.
- `connect-subscribe` opens a fresh event subscription and receives its initial snapshot.
- `connect-restart` sends the pre-restart cursor and receives a snapshot from the new host epoch.

## How to get to it (user POV)

- Start the desktop alongside the locally managed host, or use the
  [scratch desktop launch](../SKILL.md#launch) to connect to the verification host.
- A Connect client reads local discovery and uses `HostService.GetSnapshot` and `HostService.Subscribe`.

## Driving it with Connect

Use the fresh running host and the [Drive setup](../SKILL.md#drive).

- **Connect.** Run the [doctor](../SKILL.md#doctor), then retrieve the initial state and open a subscription.

  ```powershell
  ene rpc ene.host.v2.HostService/GetSnapshot > "$evidence/connection-snapshot.json"
  ene stream ene.host.v2.HostService/Subscribe '{}' --count 1 > "$evidence/connection-initial-event.json"
  ```

  Both calls must succeed. Compare the event's `snapshot.cursor.epoch` and companion ID with the initial snapshot.

- **Reconnect.** Save the first snapshot's cursor as a subscription request.

  ```powershell
  $snapshot = Get-Content "$evidence/connection-snapshot.json" -Raw | ConvertFrom-Json
  @{ after = $snapshot.cursor } | ConvertTo-Json | Set-Content -Encoding utf8 "$evidence/connection-resume.json"
  ```

  Enter `restart` in the launch terminal. Run doctor after the new `READY` line, then run
  `ene stream ene.host.v2.HostService/Subscribe "@$evidence/connection-resume.json" --count 1`.
  Expect a snapshot for the same default companion and a different `cursor.epoch`.

## Gotchas

- Each host restart may change the port and always replaces the Owner token. Pass the discovery path to the helper so each call reads the current target.
- A subscription using the current cursor can stay idle until the next event. Use the empty request for the initial snapshot.
- The desktop opens a fresh subscription after reconnecting. The saved-cursor
  recipe exercises Connect directly.
- The `自動起動したホストも一緒に終了` preference requires a desktop-managed local host.
  In the [Linux walkthrough](../references/linux.md#rename-from-the-linux-desktop),
  doctor checks that the independently launched host stays up after the attached desktop exits.
- Remote HTTPS and the desktop reconnect UI require their own entry-point checks.
