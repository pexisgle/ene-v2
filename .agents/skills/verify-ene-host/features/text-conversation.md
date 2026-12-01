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
  in the conversation composer and send it. Choose `履歴を表示` in the conversation
  menu to open the full history. On Linux the tray requires a StatusNotifierItem host.
- A Connect client sends through `ChatService.Send`, follows `HostService.Subscribe`,
  and reads stored messages through `ChatService.GetHistory`.

## Driving it with Connect

On a fresh host, run the no-model journey before
[Provider and model setup](provider-setup.md). After setup, repeat the send with a new
request key and a new cursor to verify the reply. Use the same synthetic message for both.

- **Capture a cursor and send.**

  ```powershell
  $requestKey = 'verify-no-model' # Use 'verify-dialogue' after provider setup.
  $case = "$evidence/$requestKey"
  $snapshot = ene rpc ene.host.v2.HostService/GetSnapshot | ConvertFrom-Json
  @{ after = $snapshot.cursor } | ConvertTo-Json | Set-Content -Encoding utf8 "$case-cursor.json"
  $request = @{
    mutation = @{ requestKey = $requestKey }
    companionId = 'ene'
    text = 'Reply with the word apricot.'
  } | ConvertTo-Json
  $request | Set-Content -Encoding utf8 "$case-send.json"
  ene rpc ene.host.v2.ChatService/Send "@$case-send.json" > "$case-receipt.json"
  ```

  Require a receipt with an ID. Match it to the `turnId` in message and turn records.

- **Read the no-model failure.** On the host with no dialogue model, capture the events.

  ```powershell
  ene stream ene.host.v2.HostService/Subscribe "@$case-cursor.json" --count 3 > "$case-events.json"
  ene rpc ene.host.v2.ChatService/GetHistory '{"companionId":"ene","limit":10}' > "$case-history.json"
  ```

  Expect the user message, the notice `対話モデルを設定してください。`, and
  `OUTCOME_FAILED` for the receipt's turn. History should contain the user message.

- **Read the configured reply.** Run
  `ene rpc ene.host.v2.ChatService/GetHistory '{"companionId":"ene","limit":10}'`
  until the response includes the user's input and an assistant reply with the same
  `turnId`. The fixture replies `apricot`.
  Enter `restart`, wait for doctor to pass, and capture another history response. Require
  the same message IDs, text, roles, and turn ID.

## Gotchas

- The clean host can accept and store a user message without a dialogue model. Report a
  failed precondition for the reply journey if its provider is missing.
- Keep the cursor from before the send. A subscription opened from the current cursor
  waits for future events.
- Use a fresh request key for each new user message.
