# Text conversation

The owner can send a message to a companion, follow the turn, and reopen the stored
conversation after a client reconnect or host restart.

## Sub-features

- `chat-send` receives a turn receipt and persists the user's message.
- `chat-reply` completes the turn and stores a companion reply.
- `chat-no-model` reports that dialogue needs configuration and ends the turn as failed.
- `chat-history` restores the same message and reply after a host restart.

## How to get to it (user POV)

- Left-click the desktop tray icon or choose `会話を開く` from its menu. Enter a message
  in the conversation composer and send it. Reopen the conversation to see its history.
- A Connect client sends through `ChatService.Send`, follows `HostService.Subscribe`,
  and reads stored messages through `ChatService.GetHistory`.

## Driving it with Connect

For the reply journey, first complete [Provider and model setup](provider-setup.md).
The no-model journey starts with a separate fresh host. Use the same synthetic message
in either run.

- **Capture a cursor and send.**

  ```powershell
  $snapshot = ene rpc ene.host.v2.HostService/GetSnapshot | ConvertFrom-Json
  @{ after = $snapshot.cursor } | ConvertTo-Json | Set-Content -Encoding utf8 "$evidence/chat-cursor.json"
  $request = '{"mutation":{"requestKey":"verify-dialogue-1"},"companionId":"ene","text":"Reply with the word apricot."}'
  $request | Set-Content -Encoding utf8 "$evidence/chat-send.json"
  ene rpc ene.host.v2.ChatService/Send "@$evidence/chat-send.json" > "$evidence/chat-receipt.json"
  ```

  Require a receipt with an ID. Use that ID as `turnId` in the event and history checks.

- **Read the configured reply.** Run
  `ene rpc ene.host.v2.ChatService/GetHistory '{"companionId":"ene","limit":10}'`
  until the response includes the user's input and an assistant reply with the same
  `turnId`. For a deterministic provider fixture, compare the saved reply to its expected text.
  Enter `restart`, wait for doctor to pass, and capture another history response. Require
  the same message IDs, text, roles, and turn ID.

- **Read the no-model failure.** On the host with no dialogue model, capture the events.

  ```powershell
  ene stream ene.host.v2.HostService/Subscribe "@$evidence/chat-cursor.json" --count 3
  ene rpc ene.host.v2.ChatService/GetHistory '{"companionId":"ene","limit":10}'
  ```

  Expect the user message, the notice `対話モデルを設定してください。`, and
  `OUTCOME_FAILED` for the receipt's turn. History should contain the user message.

## Gotchas

- The clean host can accept and store a user message without a dialogue model. Report a
  failed precondition for the reply journey if its provider is missing.
- Keep the cursor from before the send. A subscription opened from the current cursor
  waits for future events.
- Use a fresh request key for each new user message.
