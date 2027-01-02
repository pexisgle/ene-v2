# ホスト API 仕様（HTTP + WebSocket）

> **ステータス: 目標とする設計（一部だけ実装済み）**　ここに書くのは ene の理想の姿で、クレート名・API・画面は現行のコードにまだ存在しないものを含みます。現在の動作はソースコードとテストを確かめてください。

この文書では `ene-host` と各クライアント（`Presence` / `Node`）を結ぶ通信プロトコル `ene-protocol` の正式仕様を定めます。
全体の責務分離は [全体アーキテクチャ](architecture.md)、論理ロールと刺激・表現の概念は [中核概念モデル](design/core-concepts.md)、アクセス保護境界は [作業実行の設計](design/work.md#5-ホスト接続とアクセス保護境界) を参照してください。

---

## 1. 通信アーキテクチャと 3 系統の分離

ブラウザ・iOS/Android・デスクトップ・ラズパイ・任意言語のサードパーティクライアントが標準ライブラリだけで接続できるよう、通信は HTTP + WebSocket（Control WS は純粋 JSON、Voice WS は制御 JSON + ヘッダ付き Binary PCM / Opus）で構成します。`Presence` の操作は HTTP、Host からの通知は Control WS と向きを分け、同じ操作の入口を 2 つ作りません。`Node` のツール実行と音声は、双方向のまま WebSocket を使います。すべての HTTP ルートと JSON 型は `axum` + `tower-http` + `aide`（または `utoipa-axum`）によって `ene-protocol` の Rust 型定義とハンドラ定義から直接 OpenAPI 3.1 / JSON Schema を自動生成し、仕様と実装の乖離をなくします。

公式デスクトップ（`apps/ene-desktop`）は普段向き合うアバター・対話ポッドをミニマルな対話中心 UI に保ちますが、設定・管理画面やサードパーティクライアント・Web からは記憶・心・スキル・進行中作業・予定・承認ポリシー・監査ログ等もそのまま確認・編集できるよう、有効中の `HostPlugin` へディスパッチされる型付き標準リソース API（`/v1/memories`・`/v1/mind`・`/v1/skills`・`/v1/schedules`・`/v1/audit`）および汎用プラグイン管理 API（`/v1/plugins/*`）を正規 HTTP API として公開します。

| 系統 | エンドポイント | 役割とフォーマット |
| --- | --- | --- |
| 1. Control WS | `GET /v1/ws/control` | Host からの通知（状態同期・テキスト＆`Expression` ストリーム・確認カード・汎用 `Watch`）と、接続の宣言・生存確認・`Node` のツール実行と `node.event` を 1 本の純粋 JSON WebSocket に集約。`Presence` の操作は受け付けない。画像・画面キャプチャ等のバイナリは混ぜず、短命 HTTP Blob API の `blob_id` で参照する。 |
| 2. Voice WS | `GET /v1/ws/voice` | 音声入出力を使う `Presence` のみ任意で接続。制御イベントは JSON テキストフレーム、音声データは固定ヘッダ付き Binary フレーム（生 PCM または Opus）で送受信し、音声帯域が Control WS を詰まらせない。 |
| 3. HTTP API | `/v1/*` | ペアリング・端末管理、短命 Blob 送受信、`Presence` の全操作（会話の送信・停止、呼び出し、タッチと観測、確認への回答）、会話履歴、コンパニオン管理・パッケージ入出力、アバター送受信、作業参照・停止、接続・モデル検証・導入、汎用プラグイン管理（設定・導入・データ消去・アクション）、履歴消去。 |

---

## 2. 認証・端末ペアリング・保護境界

### 2-1. 端末単位のトークン発行（ペアリング）と `client_id` 束縛
- ペアリングは物理端末（Client）ごとに初回 1 回のみ行います。1 台の端末が `Presence` と複数のローカル `Node` 機能（ワークスペース操作や、子プロセスとして起動する画面操作ヘルパー等）を束ねて管理し、機能を増減したときは同じ接続上の `client.update` で動的に申告します。
- ローカル自動起動デスクトップ：`ene-desktop` が自動起動したローカルホストは所有者限定の保護ディレクトリへ、`presence` と `node` の両方を持つ端末トークンを自動発行します。
- 追加端末・単体 Node 機器のペアリング：スマホ・Web・別 PC・単体 Node 機器（ラズパイ等）は、ホスト側が発行する短命のワンタイム招待コードを使って `client_id` に束縛された固有の Bearer トークンを受け取ります。
  1. 既存の `presence` 端末が `POST /v1/pairings` で許可するロール（および任意の表示名）を指定し、`pairing_id` とワンタイム招待コード（`code`）を発行します。招待コードの平文はこの応答で 1 回だけ返し、ホストはメモリ上に SHA-256 ハッシュのみ保持します（10 分で失効、同時待機上限 16 件、再起動で破棄）。有効な招待の一覧（`GET /v1/pairings`、コード本体は含めない）や取消（`DELETE /v1/pairings/{id}`）も `presence` から行えます。
  2. 新しい端末が `POST /v1/pairings/redeem` に招待コード・自分の `client_id`・表示名を送ると、ホストは定数時間比較でコードを照合して即座に消費し、`client_id` と許可ロールに束縛された Bearer トークンを返します（1 回限り、再利用不可。ホスト自身の `local-desktop` ID は拒否）。
  3. `presence` がまだ 1 台もないヘッドレス環境では、ホスト CLI の `ene-host clients issue <client_id> [--role presence|node] [--label ...]` から直接トークンを発行します。
- `client_id` 乗っ取り防止：トークンは `client_id` と許可されたロールにサーバー側で紐づきます。他端末のトークンで別 `client_id` を名乗る接続は `4003 Forbidden` で拒否し、同一 `client_id` の正規トークンによる再接続のみ古いセッションを置き換えます。置き換えられた古いセッションは Host が閉じます。接続の登録は `session_id` で見分け、古いセッションの後始末が新しい接続や居場所を消すことはありません。
- ロールは 2 つ（＋ローカル実行保護）：認証とアクセス到達制御は Tailscale Serve や Cloudflare Tunnel + Access 等の外部境界およびペアリングに委ね、通常の運用では `presence` と `node` の 2 ロールとします。1 台が両方を持つこともでき、許可のない呼び出しは `403 Forbidden` で断ります。ただし、**ホスト上で任意の子プロセスを実行しうる操作（ローカル `stdio` コマンドを含む `POST /v1/plugins/install`、ホスト上の任意ローカルファイルパスを指定した `.gguf` 登録、および承認プラグイン `ene.approval` の無効化）は、ローカル自動起動デスクトップ／ループバック管理認可（またはホスト CLI）に限定**し、リモートのモバイル／Web ブラウザの `presence` トークン単体からホスト上の任意コード実行（RCE）へ昇格できない境界を保ちます。

  | ロール | できること | できないこと |
  | --- | --- | --- |
  | `presence` | すべての HTTP API（設定・プラグイン導入と操作・端末の追加と失効・履歴消去、会話、呼び出し、タッチと観測の送信、確認への回答を含む。ネイティブ子プロセス導入・承認無効化のみローカル認可限定）、Control WS での通知の受け取り、Voice WS | ツールの提供、`node.event` の送信 |
  | `node` | Control WS での MCP 互換ツール宣言と結果の返却、`node.event` の送信、`POST /v1/blobs`、自分が受け取った Blob の取得 | 会話・記憶・設定・監査の閲覧と変更、発言・呼び出し・観測の送信、確認への回答 |

- 紛失と失効・一時無効化：端末を失くしたときは別の `presence` かホストのコマンドラインからトークンを失効させます。ペアリング承認済みの `node` 端末は二重の許可手続きなしで即利用可能とし、一時的にツール公開を止めたいときだけ `PUT /v1/nodes/{client_id}`（`enabled: false`）で切り替えられます。

### 2-2. トランスポート別の認証と CORS / Origin 保護
- HTTP API：すべての `/v1/*` リクエスト（招待コードの交換 `POST /v1/pairings/redeem` と `GET /v1/health` を除く）で `Authorization: Bearer <token>` を必須とします。
- WebSocket（Control WS / Voice WS）の初回 `hello` フレーム認証：WS アップグレード後、クライアントは 3 秒以内に最初のメッセージとして `hello`（`auth.token` を含む）を送信します。期限超過・トークン不一致・未認証接続数の上限超過は即座にクローズ（WS ステータス `4001 Unauthorized` / `4003 Forbidden` / `4008 Timeout`）します。トークンは URL クエリに含めません。なおネイティブクライアントでは HTTP アップグレード時に `Authorization: Bearer <token>` ヘッダーを付与することも許可します（その場合 `hello.auth` は省略可）。
- CORS / `Host` / `Origin` 保護：ループバック以外の待ち受け時も Bearer 認証に加え、`Host` ヘッダー（または `ENE_ALLOWED_HOSTS`）と `Origin` 検証を維持します。ブラウザクライアント向けには `tower-http` の CORS レイヤーを用い、同一オリジン配信または `ENE_ALLOWED_ORIGINS` に明示許可されたオリジンに対してのみ厳格な CORS ヘッダー（`Access-Control-Allow-Origin`、プリフライト `OPTIONS`、`Authorization` / `Content-Type` 許可、`Access-Control-Allow-Origin: *` 禁止）を返します。遠隔接続は Tailscale Serve や Cloudflare Tunnel + Access 等の外部認証付き HTTPS / WSS 経路を前提とします。
- 同じ LAN からの直結（既定はオフ）：ラズパイなどの機器が Tailscale なしで直接つながれるよう、利用者がオンにしたときだけ LAN へ待ち受けます。
  - 通信は `rcgen` + `tokio-rustls` による TLS で必ず暗号化します。ホストは最初にオンにしたとき自己署名の証明書を作り、端末はペアリングのときにその指紋（SHA-256）を覚えます。次からは指紋が同じ相手にだけつながり、違えば接続をやめて、ペアリングのやり直しを案内します。
  - ペアリング時は招待コードとあわせてサーバー証明書の指紋（SHA-256）を端末側で確認・固定（TOFU / ピン留め）します。途中で別の証明書に差し替えられていれば接続を拒否します。
  - ブラウザーは自己署名の証明書に警告を出すので、この経路では使えません。Tailscale Serve などを使います。

---

## 3. Control WS（`/v1/ws/control`）詳細仕様

Control WS は **テキストフレーム（UTF-8 JSON）のみ** を送受信します。Binary フレームを受信した場合はプロトコル違反（`1003 Unsupported Data`）として扱います。

### 3-1. 共通エンベロープ

すべての JSON フレームは次の共通構造を持ちます。

```jsonc
{
  "v": 1,                       // プロトコルバージョン
  "type": "turn.delta",         // メッセージ種別（dot 区切り）
  "id": "<uuid>",               // 送り手が付ける ID。Client → Host では、付けると返事（reply）が返る
  "payload": { ... }            // 種別ごとの本文
}
```

#### ID と順序

- 発言・ターン・作業・確認・呼び出しなどの ID は、すべて標準の書き方の UUIDv7 です。クライアントが ID を作るときも同じです。コンパニオン・端末・プラグインの ID は、`ene` や `desk-main-01` のような文字列のままです。
- 順序は ID や時刻では決めません。発言は、ホストが保存するときに振る通し番号の順に並べます。時計が戻っても並びは崩れません。
- `GET /v1/history` の `before` と `after` には発言の ID を渡し、ホストが通し番号に直します。その発言がもうないときは `410 Gone`（`reason: "cursor_gone"`）を返すので、クライアントは履歴を読み直します。

#### 返事（`reply`）

クライアントが `id` を付けて送ったフレームには、ホストが必ず `reply` を 1 つ返します。

```jsonc
{ "v": 1, "type": "reply", "id": "<送った ID>", "payload": { "ok": true } }
{ "v": 1, "type": "reply", "id": "<送った ID>", "payload": { "ok": false, "error": { "reason": "forbidden", "message": "..." } } }
```

- 断るときの `error` は [HTTP のエラー](#エラー応答フォーマット)と同じ形です。`id` のないフレームを断るときは、`reply` の代わりに `error` を送ります。
- `reply` が表すのは、受け付けたかどうかです。ターンや作業の結末は、それぞれのイベントで知らせます。
- 返事が届かないのは接続が切れたときだけなので、つなぎ直してから送り直します。`client.update` は全体の置き換え、`node.result` は `call_id` で 1 回にまとまるので、送り直しても二重にはなりません。`node.event` は送り直しません。
- 生存確認や見守りの観測のように、返事の要らないものは `id` を付けずに送ります。`hello` には `reply` ではなく `welcome` を返します。

#### 上限と切断

値は仮のもので、試してから決めます。

| 項目 | 値 |
| --- | --- |
| 1 フレームの大きさ | 1 MiB まで |
| 1 つの接続で送り待ちにできる通知 | 512 件まで |

| 切断の番号 | 理由 | 自動でつなぎ直すか |
| --- | --- | --- |
| `4001`・`4003` | 認証の失敗・許可がない | いいえ。ペアリングを案内する |
| `4004` | 同じ端末の新しい接続に置き換えた | いいえ |
| `4006` | 版が合わない | いいえ。更新を案内する |
| `4008` | 最初の `hello` が来ない | はい |
| `4009` | 受け取りが遅く、送り待ちの上限を超えた | はい。今の状態を受け取り直す |
| `1003` | Binary フレームを送った | いいえ |
| `1009` | フレームが大きすぎる | はい。同じものは送らない |
| `1011` | 今の状態を読み出せなかった | はい |
| `1012` | ホストの再起動 | はい |

#### 版の合わない接続

1.0 までは、版をまたぐ互換を約束しません。`hello` の `v` にホストが対応していなければ、`reason: "unsupported_version"` とホストが対応する版の一覧を返し、`4006` で接続を閉じます。クライアントは、どちらを更新すればよいかを利用者に示します。`GET /v1/health` でも、つなぐ前に対応する版を確かめられます。

### 3-2. 接続確立（`hello` → `welcome`）とロール宣言

1 つの接続はトークンに許可された範囲内で `presence` と `node` の **片方または両方** を宣言します。宣言内容が変わった場合は同じ接続上で `client.update` を送ります。変わった所だけでなく `presence`・`node`・`watch_kinds` の全体を送り、Host は丸ごと置き換えます。

**Client → Host: `hello`**
```jsonc
{
  "v": 1,
  "type": "hello",
  "payload": {
    "auth": { "token": "..." },                 // HTTP Bearer 済みなら省略可
    "client_id": "desk-main-01",                // トークンに束縛された安定 ID と一致必須
    "label": "My Windows PC",                   // 表示名（最大 256 文字）
    "watch_kinds": ["window.focus", "window.blur", "window.title_change"], // 任意：見張れる出来事。どちらのロールでも宣言できる
    "presence": {                               // Presence ロールを持たない場合は null/省略
      "audio": { "input": true, "output": true, "interruptible": true },
      "approval_ui": true,
      "body": {                                 // 表現カタログ。空なら Body タグ指示を出さない
        "expressions": ["neutral", "happy", "surprised", "sad"],
        "motions": [
          { "name": "wave", "loop": false, "resting": false },
          { "name": "idle", "loop": true, "resting": true }
        ],
        "looks": ["user", "away", "point"],
        "effects": ["celebrate"]
      }
    },
    "node": {                                   // Node ロールを持たない場合は null/省略（ツール定義は rmcp / MCP 標準の Tool + ToolAnnotations 互換）
      "summary": "Windows desktop workspace & screen control", // Progressive Disclosure のカタログ用 1 行概要
      "tools": [
        {
          "name": "workspace.read",             // Node 内で一意なツール名（公開時は node_<id>__workspace_read）
          "title": "ファイルを読み取る",
          "description": "Read a UTF-8 text file in the configured workspace.",
          "inputSchema": { "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] },
          "annotations": {                      // MCP 標準の ToolAnnotations（未指定時は risk へ正規化）
            "readOnlyHint": true,
            "destructiveHint": false,
            "openWorldHint": false
          },
          "risk": "read_only",                  // read_only | mutating | external（annotations と相互変換可・Node の申告を信頼）
          "command": false,                     // 任意のコマンドを実行するツールなら true（危険度とは別の印）
          "subjects": [{ "argument": "path", "kind": "path" }],
          "immediate": false                    // true なら切断時に再接続を待たず即終了
        }
      ],
      "unfinished": [                           // 実行中または結果を渡し損ねた call_id 一覧
        { "call_id": "<uuid>", "state": "running" }
      ]
    }
  }
}
```

ツールの `risk` の 3 区分は [作業実行の設計](design/work.md#危険度の区分) に定めます。

`hello.presence.body` とインライン `Expression` タグは次のとおり 1 対 1 で対応します。

| `hello.presence.body` のキー | インラインタグ `<kind>` | `turn.expression` / `voice.segment_start` の `kind` |
| --- | --- | --- |
| `expressions` | `[[expr:<name>]]` | `"expr"` |
| `motions` | `[[motion:<name> ...]]` | `"motion"` |
| `looks` | `[[look:<name> ...]]` | `"look"` |
| `effects` | `[[effect:<name> ...]]` | `"effect"` |

Host → Client: `welcome`
- 新しい `session_id`（Voice WS との紐付けに使う）を返し、直後にフル状態（`state.snapshot`、Presence 向けには `state.settings`）を送信します。初回の接続でも再接続でも同じです。
- 切断中のイベントは再送しません。状態は `state.snapshot`、途中の返答は `active_turns` の `buffered_text`、増えた発言は履歴の取得で追いつきます（[3-3](#3-3-状態同期stateと生存確認)）。切断中の `turn.expression` は届きません。過ぎた仕草を後から再生しても意味がないためです。
- Host はスナップショットの作成と通知の購読開始を切れ目なく行います。スナップショットに含めた変化を後から二重に送ることも、間の変化を落とすこともありません。
- `node` ロールのみの接続には確認カード詳細などの機密を含む `interactions` や `state.settings` を配信せず、安全ガード用の最小フラグ `state.guard`（`{ "interaction_pending": bool }`）のみを配信します（最小権限）。

#### コンパニオンの居場所

コンパニオンがどの端末にいるかは Host が決めて持ちます。`hello` と `client.update` は居場所を変えず、接続した端末は `state.presences` の `active_companion_ids` で今の居場所を知るだけです。スリープから戻った PC が自動で再接続しても、外出先の端末からコンパニオンを連れ戻すことはありません。

- 呼び出す `POST /v1/companions/{id}/call`：利用者が「呼び出す」「呼び戻す」を選んだときだけ送ります。後勝ちでこの端末へ移り、元の端末には `state.presences` で知らせます。
  - 話している途中なら、返事は止めません。Host は新しい端末へ、`turn.delta` の `cleared: true` に続けてそこまでの全文を送り、その後の文字も新しい端末へ送ります。声は元の端末へ `voice.stop` を送って止め、次の文から新しい端末で話します。
- 休ませる `POST /v1/companions/{id}/dismiss`：この端末にいるコンパニオンを休ませます。次に呼び出されるまで、どの端末にも現れません。
- どちらも本文はなく、`204 No Content` を返します。送った端末はトークンの `client_id` で決まります。呼び出す端末が `presence` として Control WS につながっていないときと、休ませる相手がこの端末にいないときは、`409 Conflict`（`not_present`）を返します。
- まだ居場所のないコンパニオンと、居た端末の切断が確定した（[3-3](#3-3-状態同期stateと生存確認)）コンパニオンは、次につながった Presence へ Host が置きます。休ませたコンパニオンは対象にしません。
- Host は居場所を世代番号付きで保存します。番号は居場所が変わるたびに進み、移る前の端末あてに始まった出力や操作を見分けるのに使います。

### 3-3. 状態同期（`state.*`）と生存確認

- 初回同期：`state.snapshot`（`host_version`, `latest_message_id`［履歴差分補完のウォーターマーク］, `history_epoch`［発言が消えるたびに進む番号］, `companions`［各 `revision` 付き］, `presences`［各端末の排他 `active_companion_ids` と音声出力の床 `voice_floor_client_id` を含む］, `nodes`［有効状態・`revision` を含む］, `work_sessions`［進行中・確認待ちの概要。発端 `origin` を含む］, `unread_notices`［不在中に完了した報告や保留確認の要約］, `interactions`［Presence 向け］, `active_turns`［`origin_utterance_id` と、発話途中のターンはそこまでの確定済み出力 `buffered_text` を含む］）と `state.settings`（`connections`, `model_assignments`, `plugins`, `last_checks`, `presets`。各エンティティに楽観ロック用 `revision: u64` を付与）を配信します。切断中に増えた確定メッセージは、`latest_message_id` を上限基準として `GET /v1/history?after=<last_known_msg_id>` で欠落・重複なく補完します。`history_epoch` が手元の値と違えば、切断中に消えた発言があるので、手元の履歴を捨てて取り直します。
- 変更時の領域再送：コンパニオン一覧・接続中 Presence（排他移動による `active_companion_ids` の変化を含む）/Node・音声 Floor・作業セッション概要・設定が変わったときは該当領域全体（例：`state.companions`, `state.presences`, `state.nodes`, `state.work_sessions`, `state.settings`）を再送してズレを防ぎます。
- 高頻度イベント：テキスト生成（`turn.delta`）、無音声時の身体表現（`turn.expression`）、ターン状態（`turn.state`）、確定メッセージ（`chat.message`）、確認カード（`interaction.open` / `interaction.closed`）、確認待ち最小フラグ（`state.guard`）、履歴消去（`history.erased`）は差分イベントとして配信します。
- 生存確認と切断猶予：10 秒ごとに `ping` / `pong` を行い、25 秒無応答で切断とみなします。切断後 30 秒（猶予期間）は Node と、その Node で実行中の操作を保持し、30 秒経過で切断確定とします。利用者への確認は端末の切断では失効せず、回答されるか元の作業が終わるまで残り、次につながった Presence へ `state.snapshot` の `interactions` で届きます。

### 3-4. 統一 `Stimulus` の入口

Host の中ではどれも同じ `Stimulus` ですが、入口は種類ごとに 1 つに決めます。`kind` は Host が入口から付けるので、`node` が利用者の発言を名乗ることはできません。

| `kind` | 入口 | 指定できる `urgency` |
| --- | --- | --- |
| `user.text` | `POST /v1/chat/send`（文字）、Voice WS の確定した転写（音声） | 指定しない（常に `interrupt`） |
| `presence.touch` | `POST /v1/stimuli` | `drop_if_busy` / `background` |
| `presence.observation` | `POST /v1/stimuli` | `queue` / `drop_if_busy` / `background` |
| `node.event` | Control WS の `node.event` | `queue` / `drop_if_busy` / `background` |

画像や画面キャプチャを伴う場合は、事前に `POST /v1/blobs` でアップロードして得た短命 `blob_id` を指定します。

`watch_kinds` で宣言した出来事は、`presence` ロールを持つ端末なら画面とウィンドウの変化を `presence.observation` で、それ以外（センサーや外部通知、および `node` だけの端末）は `node.event` で送ります。`watch_ids` はどちらにも付けられます。

`POST /v1/chat/send` の本文は次のとおりです。

```jsonc
{
  "utterance_id": "<uuid>",                     // 端末が作る発言の ID。UUID でなければ 400。再送しても 1 回だけ受理する
  "companion_id": "ene",                        // 答える相手。省略時はこの端末の active_companion_ids 内で発言権を調停
  "text": "昨日のメモを整理しておいて",
  "attachments": [],                            // UTF-8 テキスト添付（1 件 3 KiB / 最大 3 件）
  "blob_ids": []                                // 事前にアップロードした短命画像の参照 ID
}
```

- `202 Accepted`（本文なし）は、発言の保存が済んだことを表します。受け付けた後に端末が切断しても、ターンは始まります。`utterance_id` は発言と一緒に保存し、再起動の後の再送も 1 回にまとめます。返答は待たず、Control WS の通知で届きます。
- 相手がこの端末にいなければ `409 Conflict`（`not_present`）を返します。トークンの問題ではないので `401` は使いません。切断の猶予中（[3-3](#3-3-状態同期stateと生存確認)）は、まだこの端末にいるものとして受け付けます。
- 再接続したとき、受理された発言が履歴にも `active_turns` にもなければ、返答の前に失敗して取り消されています。端末は手元の文を入力欄へ戻します。

`POST /v1/stimuli` の本文と `node.event` の `payload` は、`kind` を除いて同じ形です。`POST /v1/stimuli` は、捨てた場合も `202 Accepted`（本文なし）を返します。相手がこの端末にいないときは `POST /v1/chat/send` と同じく `not_present` です。`node.event` の相手は、どの端末にいても構いません。

```jsonc
{
  "kind": "presence.observation",               // POST /v1/stimuli のみ。presence.touch | presence.observation。ほかは 400
  "urgency": "drop_if_busy",
  "target_companion_id": "ene",                 // 任意
  "text": "エディターに切り替えた",
  "app": "Code",                               // 任意。観測の対象アプリ名。見守りから外すアプリの照合に使う
  "watch_ids": [],                              // 一致した Watch ID（presence.observation と node.event）
  "blob_ids": [],
  "local_only": false                           // presence.observation 用。true なら画像と元の本文をローカル以外のモデルへ渡さない
}
```

### 3-5. 対話ストリームと Expression（Host → Presence）

利用者の発言 1 つに、端末が作った `utterance_id`（UUID。文字は `POST /v1/chat/send`、音声は `voice.start` の値）が 1 つ対応します。その発言から始まったターンは、すべて `origin_utterance_id` にこの値を持ちます。複数のコンパニオンが同席していれば 1 つの発言から複数のターンが始まり、掛け合いで続いたターンも同じ値を引き継ぎます。予定や自発の声かけのように、利用者の発言から始まっていないターンでは省略します。

- `turn.state`：`{ companion_id, turn_id, origin_utterance_id?, origin_client_id?, phase: "thinking"|"speaking"|"completed"|"stopped"|"failed", failure?: { reason, retracted_text? } }`
  - 各状態の意味は[ターンの状態](design/core-concepts.md#ターンの状態)に定めます。
- `turn.delta`：`{ companion_id, turn_id, origin_utterance_id?, text }` または `{ ..., cleared: true }`（表示用テキストのみ。許可 4 種の `[[...]]` タグおよび `[[silent]]` は除去済み）
- `turn.expression`：音声出力 OFF（または音声なしターン／無言反応）のときに配信される身体表現イベント `{ companion_id, turn_id, origin_utterance_id?, expressions: [{ kind, name, params }] }`。音声 ON のときは Voice WS の `voice.segment_start` へ文章単位（文途中タグの文字位置比率 `offset_ratio` 付き）で載せて再生タイミングと同期します。
- `chat.message`：確定して SQLite に保存されたメッセージ `{ id, speaker_kind: "user"|"companion", companion_id?, speaker_name, turn_id?, cause?: { kind, label }, origin_utterance_id?, origin_client_id?, witness_companion_ids, input?: "typed"|"voice", text, attachments, interrupted, created_at }`（`cause` は、利用者の発言ではないきっかけで話したときの見出し。キャラ視点の連続表示にも、別端末で同時並行した会話の並列 UI 表示にもそのまま使える正規化ペイロード）。

### 3-6. 汎用確認 `Interaction`（承認カード等のやり取り）

- **Host → Presence (`approval_ui: true`): `interaction.open`**
  ```jsonc
  {
    "type": "interaction.open",
    "payload": {
      "interaction_id": "<uuid>",
      "display": "open",                        // open（カードを開く） | badge（印だけを出す）
      "companion_id": "ene",
      "scope": { "kind": "run", "id": "<uuid>" },
      "title": "メールを送信",
      "source_label": "Mail MCP",
      "operation": "mail.send",
      "subjects": ["client@example.com"],
      "arguments_json": "{...}",
      "risk": "external",                       // read_only | mutating | external（この呼び出しの危険度）
      "command": false,                         // コマンドの実行なら true
      "choices": [
        { "id": "allow_once", "label": "今回だけ承認", "style": "primary" },
        { "id": "deny", "label": "やめる", "style": "danger" },
        { "id": "always_allow", "label": "次回から常に許可", "style": "lasting_warning", "detail": "Mail MCP の「メールを送信」" }
      ]
    }
  }
  ```
- **Presence → Host: `POST /v1/interactions/{id}/answer`**
  `{ "choice_id": "allow_once" }`（最初に届いた答えだけを受け付ける。すでに閉じた確認には `409 Conflict` を返す）
- **Presence → Host: `POST /v1/interactions/{id}/defer`**
  本文なし（カードを「あとで答える」で閉じた。確認は保留のまま残り、声・文字でも後から答えられる。`state.guard` の `interaction_pending` は、カードを表示している Presence がある間だけ `true` になる）
- **Host → Presence: `interaction.closed`**
  `{ "interaction_id": "<uuid>", "reason": "answered"|"cancelled"|"expired" }`
- `interaction.open` は利用者本人の答えが要る確認（`answerer: user`、または `answerer: companion` から「頭」が本人確認へ昇格させたもの）にだけ送ります。普段の「自動」モードでは `① 高速静的ルール → ② Auto判断LLM（DecisionModel・会話文脈と直前観測を参照） → ③ 頭（会話文脈で同意済みなら `answer_interaction` で裏側承認、未同意なら `escalate_to_user` で `user` へ昇格して `interaction.open` を配信）` の 3 段階で大半が自動処理されるため、メール送信や決済など本当に重要な操作以外でカードは出ません。
- ツールの確認の `choices` の `id` は、`allow_once`（今回だけ）・`allow_scope`（この作業の間、フォルダーやコマンド単位でまとめて）・`always_allow`（次回から常に）・`deny` の 4 つです。確認を求めたフックが、対応するものだけを表示文と一緒に返し、コアが 1 枚のカードにまとめます。標準の承認プラグインは、外部送信や広い削除には `allow_scope` を出しません。広い許可があっても、これらは毎回判定へ回るためです。その `always_allow` は、広い範囲ではなくその操作だけ（例：`git push`、Mail MCP の「メールを送信」）を名指しで許可します。複数のフックが確認を求めても、カードは 1 枚にまとめます（[判定のまとめ方](design/plugins.md#3-3-判定のまとめ方と確認待ち)）。
- 本人の答えはカード（`POST /v1/interactions/{id}/answer`：カーネルが直接検証）でも声・文字でも受け付けます。声・文字のときは「頭」が意味を読み取り、確認より後に届いた本人の発言（`user.text`）の ID を添えて回答します。Host はその発言 ID の実在と順序を検証してから再開します（自然言語の賛否解釈自体はモデルが担うため、取り消せない `external` 操作で確実に拒否・承認したい場合はカードのボタン操作も常に利用できます）。

### 3-7. Node ツール実行（MCP 互換 1 往復 `invoke` ＋ `call_id` 冪等性 ＋ `unfinished` 突合）

有効な Node に対し、フック鎖を通過した呼び出しを Host から Node へ送ります。引数と結果は `rmcp`（MCP の `CallToolRequestParam` / `CallToolResult`）互換の JSON 構造とし、公式デスクトップのローカル MCP 束ねや `cua-driver` を変換なしで中継できます。

- Host → Node: `node.invoke`
  `{ "call_id": "<uuid>", "companion_id": "ene", "name": "workspace.edit", "arguments": { ... }, "readable_blob_ids": [], "timeout_ms": 180000 }`（`readable_blob_ids` に明示された Blob のみ、その Node トークンでの `GET /v1/blobs/{id}` を認可します）
- Host → Node: `node.cancel`
  `{ "call_id": "<uuid>" }`（ターン/作業中断、タイムアウト時。Node は子プロセスごと停止し結果は送りません）
- Node → Host: `node.result`
  `{ "call_id": "<uuid>", "outcome": "completed"|"failed"|"cancelled", "result": { "content": [{ "type": "text", "text": "..." }, { "type": "blob", "blob_id": "<uuid>", "mimeType": "image/png" }], "isError": false } }`（画面キャプチャ等の画像結果は事前に `POST /v1/blobs` で登録して `type: "blob"` 要素で渡します）

Node 側は二重実行を防ぐため次の 2 つの規約を守ります。
1. 同じ `call_id` は 1 回しか実行しません。実行中または完了後 300 秒（5 分）以内の `call_id` を記憶し、再送を受けたら再実行せず現在の状態または保存済みの結果を返します。
2. 届け終えていない結果は完了から 300 秒（5 分）保持し（切断検知最大 25 秒＋再接続猶予 30 秒に対して十分な余裕を持たせます）、再接続時の `hello.node.unfinished` に列挙して、直後に `node.result` を再送します。

| Host の記録 | 再接続時の `hello.node.unfinished` | Host の扱い |
| --- | --- | --- |
| 送信済み・未完了 | `running` / `completed` で含まれる | 継続待機（または再送される `node.result` を受理） |
| 送信済み・未完了 | 含まれない | 「結果不明（`unknown`）」として確定し、AI に正直に報告（自動再送しない） |
| 記録なし（キャンセル済・期限切れ） | 含まれる | 即座に `node.cancel` を送る |

### 3-8. 汎用 `Watch`（Host → Client: `watch.set`）

Host は接続中 Client の `watch_kinds` に合致する監視条件の最新一覧を `watch.set` で一括同期します。

```jsonc
{
  "type": "watch.set",
  "payload": {
    "rules": [
      {
        "watch_id": "<uuid>",
        "kind": "window.focus",                 // 端末が宣言した watch_kinds のいずれか
        "filter": { "match": "app_id", "pattern": "code" }
      }
    ]
  }
}
```

### 3-9. 配る先

どの端末も同じ人のものなので、配る先は秘密を守るためではなく、通信量と気の散りやすさで決めます。

| 配るもの | コンパニオンが居る `presence` | ほかの `presence` | `node` だけの端末 |
| --- | --- | --- | --- |
| 確定した発言（`chat.message`）・ターンの状態（`turn.state`） | ○ | ○ | — |
| 途中の文字（`turn.delta`）・表情（`turn.expression`） | ○ | — | — |
| 確認（`interaction.open`・`interaction.closed`） | `display: "open"` | `display: "badge"` | — |
| 一覧・居場所・設定（`state.*`） | ○ | ○ | — |
| 確認待ちの印（`state.guard`） | ○ | ○ | ○ |

- 確認は `approval_ui: true` の端末だけに配ります。コンパニオンがどこにも居ないときと、居る端末がカードを出せないときは、配る全端末を `open` にします。
- 居場所が変わったら、新しい `display` で `interaction.open` を送り直します。
- 1 か所で答えたら、`interaction.closed` でほかの端末のカードと印も消します。

---

## 4. Voice WS（`/v1/ws/voice`）詳細仕様

音声入出力を行う `Presence` のみが開く専用 WebSocket です。

### 4-1. 接続確立・Control WS との紐付け・Floor 制御
- 初回 `hello`：認証方式は Control WS と同じ（初回 `hello` または HTTP Bearer）。`payload` に `client_id` と対応する Control WS の `session_id` を含めます。対応する Control WS セッションが終了・失効した場合、Host は Voice WS も自動的に閉じます。
- 音声出力の床（Floor）：複数 Presence が同時に Voice WS を接続している場合、Host はアクティブな 1 つの Presence にのみ音声出力の床（`voice_floor_client_id`）を割り当て、`state.presences` で通知します。床を持たない Presence へは音声 PCM を配信しません。

### 4-2. Binary フレームの共通固定ヘッダ
割り込み直後の残留チャンクや複数セグメントの混線を防ぐため、Voice WS で送受信する **すべての Binary フレーム** は次の軽量ヘッダを先頭に付与します。

```text
+--------+--------+------------------+--------------+-------------------------+
| magic  | flags  | utterance_id     | segment_id   | payload                 |
| 2 byte | 2 byte | 16 byte (UUID)   | 4 byte (u32) | 残り全バイト            |
| "EV"   | big-end| big-endian bytes | big-endian   | PCM s16le または Opus   |
+--------+--------+------------------+--------------+-------------------------+
```
- `flags` の下位ビットはペイロード形式（`0`: `pcm_s16le`［ローカル既定、入力 16 kHz / 出力 24 kHz］、`1`: `opus`［モバイル・遠隔回線向けの低帯域圧縮フレーム］）を表し、`voice.start` / `voice.segment_start` の `format` 宣言と一致させます。
- 音声入力（Presence → Host）時は `segment_id = 0` を設定します。
- 割り込み（`voice.stop`）受信後、クライアントは停止対象 `utterance_id` に一致する後続 Binary フレームをヘッダ比較のみで即座に破棄できます。

### 4-3. 音声入力（Presence → Host）
1. JSON `voice.start`：`{ "utterance_id": "<uuid>", "sample_rate": 16000, "channels": 1, "format": "pcm_s16le", "push_to_talk": false }`（モバイル等では `"format": "opus"` も指定可）
2. Binary フレーム：上記固定ヘッダ付き音声チャンク（PCM または Opus）を連続送信。
3. JSON `voice.pause`：発話の区切り（間が空いた）。Host は直前の区切りからの増分チャンクのみを転写（単一スロットのローカル STT がビジーな場合は途中転写をスキップして `voice.end` を優先）し、JSON `voice.transcript`（`is_final: false`）を返す。先頭からの累積再転写による $O(K^2)$ 負荷はかけない。
4. JSON `voice.end`：話し終わり確定。Host は残りの確定転写 `voice.transcript`（`is_final: true`）を返し、対話ターンを開始する。始まったターンは `origin_utterance_id` にこの `utterance_id` を持つ。`voice.end` 前に回線が瞬断した場合は、自動送信はせず、直前の `voice.pause` までに転写済みのテキストをクライアント入力欄の下書き候補として残せるようにする。

### 4-4. 音声出力と Expression の文章単位同期（Host → Presence）
Host は日本語のアクセント・抑揚を崩さないよう、返答を **文章単位（文頭・句点単位）** で区切って TTS 合成し、次の順序で配信します（文の途中で現れた表現タグは TTS をぶつ切りにせず、文内の文字位置比率 `offset_ratio: 0.0..=1.0` を添えて同じセグメントに載せます）。

1. **JSON `voice.segment_start`**（音声バイナリの直前に送る）
   ```jsonc
   {
     "type": "voice.segment_start",
     "payload": {
       "utterance_id": "<uuid>",                 // この読み上げの ID（利用者の発言の ID とは別）
       "segment_id": 1,
       "companion_id": "ene",
       "turn_id": "<uuid>",
       "sample_rate": 24000,
       "format": "pcm_s16le",                    // pcm_s16le | opus
       "caption": "えっ、本当！？",               // 表示用キャプション（タグ除去済み）
       "expressions": [                          // この文の再生進行（offset_ratio）に同期して発火する Body 演出
         { "kind": "expr", "name": "surprised", "params": {}, "offset_ratio": 0.0 }
       ]
     }
   }
   ```
2. **Binary フレーム**：固定ヘッダ付き 24 kHz モノラル音声チャンク（PCM または Opus、複数回）。
3. **JSON `voice.segment_end`** / **JSON `voice.end`**：文または発話全体の送信完了。
4. **JSON `voice.stop`**（割り込み時）：`{ "utterance_id": "<uuid>", "companion_id": "..." }`。クライアントは該当 `utterance_id` の再生キューを即座に破棄して停止する。

Presence のスピーカーは `(utterance_id, segment_id, caption, expressions, pcm)` を再生キューに積み、**そのセグメントの PCM 先頭が実際に再生され始めた瞬間に `expressions` を発火**します。これにより、どの TTS エンジンを使っても表情・仕草が音声とズレません。

---

## 5. HTTP API（`/v1/*`）仕様概要

必要なロールは `/v1/health`・ペアリングの申請と受け取り・Blob を除き、すべて `presence` です（[2-1](#2-1-端末単位のトークン発行ペアリングと-client_id-束縛)）。すべての更新系エンドポイントは `revision` による楽観的ロック（新規作成は `0`）を行い、競合時は `409 Conflict`（`ErrorReason::ChangedElsewhere`）を返します。削除は冪等（対象不在でも `204 No Content`）です。

| 領域 | メソッド・パス | 用途 |
| --- | --- | --- |
| 基本・疎通 | `GET /v1/health` | ホスト稼働状態・対応するプロトコルの版の確認 |
| | `GET /v1/openapi.json` | サーバー実装から自動生成された OpenAPI 3.1 スキーマ（HTTP 全ルート＋Control WS 共有型。認証不要） |
| 画面の配信 | `GET /` | 公式の Web 版を同一オリジンで配信するために空けておく。Web 版ができるまでは `404` |
| ペアリング・端末 | `POST /v1/pairings` / `GET /v1/pairings` / `DELETE /v1/pairings/{id}` / `POST /v1/pairings/redeem` | `presence` による短命ワンタイム招待コードの発行・一覧（コード非表示）・取消、および新規端末・Node による招待コードとトークンの 1 回限り交換 |
| | `GET /v1/clients` / `DELETE /v1/clients/{client_id}` | ペアリング済み端末の一覧・トークン失効 |
| | `GET /v1/nodes` / `PUT /v1/nodes/{client_id}` | ペアリング済み Node 端末の一覧・有効/一時無効の切替（ペアリング承認時は既定で有効） |
| 短命 Blob | `POST /v1/blobs` / `GET /v1/blobs/{id}` | 画面キャプチャや画像添付の一時アップロード・取得（未参照 Blob は短時間 TTL、未圧縮の対話ターンおよび進行中 `WorkSession` が参照中の分は KV キャッシュと推論署名を壊さないよう次の `on_compact` および総容量上限まで保持。会話ログ自体には永続化しない） |
| コンパニオン | `PUT /v1/companions/{id}` / `DELETE /v1/companions/{id}` | 作成・更新・削除（会話中・作業中は `409` で拒否、削除時は全プラグインへ `on_companion_deleted` を伝播）。複製は、姿・声・`Profile` を写した内容で新しい ID を作成する。同席した会話でのその子の発言は既定で残し、`?shared_messages=delete` を付けたときだけ消す（[消える範囲](design/core-concepts.md#コンパニオンの複製と削除)） |
| | `POST /v1/companions/{id}/call` / `POST /v1/companions/{id}/dismiss` | この端末へ呼び出す／休ませる（[居場所](#コンパニオンの居場所)） |
| | `POST /v1/companions/{id}/export` / `POST /v1/companions/import` | キャラクターパッケージの書き出し（形式バージョン付与・VRM 再配布ライセンス検査・`avatar_withheld`）／取り込み |
| | `GET /v1/avatars/{sha256}` / `PUT /v1/avatars` | アバター VRM バイナリの取得・登録（内容の SHA-256 を ID とし、最大サイズ制限あり） |
| **会話・確認** | `POST /v1/chat/send` | テキスト送信（端末が作った `utterance_id` で冪等受付 → `202 Accepted`。[3-4](#3-4-統一-stimulus-の入口)） |
| | `POST /v1/stimuli` | タッチと観測の送信 |
| | `POST /v1/utterances/{utterance_id}/stop` / `POST /v1/turns/{turn_id}/stop` | その発言から始まったターンを掛け合いの続きも含めてすべて停止／1 つのターンだけを停止 |
| | `GET /v1/history?companion_id=&before=&after=&limit=` | 履歴のページ取得および再接続時の前方差分取得。`companion_id` 指定時はそのキャラの連続タイムライン（`companion_timeline` 結合）、省略時はユーザー視点のマスター発言ログ（`witness_companion_ids`・`origin_client_id` 付き。内部ツール呼び出しや動的末尾は含めない） |
| | `POST /v1/interactions/{id}/answer` / `POST /v1/interactions/{id}/defer` | 汎用確認への回答／「あとで答える」（[3-6](#3-6-汎用確認-interaction承認カード等のやり取り)） |
| **作業** | `GET /v1/work/sessions` / `POST /v1/work/sessions/{id}/stop` | 作業セッション一覧の参照・作業の明示中断 |
| **設定・接続** | `GET /v1/settings/host` / `PUT /v1/settings/host` | ホスト全体の設定（定期予定や静音時間帯の基準となる IANA `timezone`、LAN 直結の有効化等）の取得・保存。設定本体は `config.json`（`AppConfig` として `Default < config.json < ENE_* 環境変数 < CLI 引数` を `figment` で解決）へアトミックに書き戻し、稼働中の外部手動編集を検知した場合は上書きせず `409 changed_elsewhere` を返す |
| | `POST /v1/backup` | ホストを停止せずに `rusqlite` Online Backup API（`VACUUM INTO`）で状態 DB の整合スナップショットを作成（ローカル認可限定） |
| | `PUT /v1/connections/{id}` / `DELETE /v1/connections/{id}` | プロバイダー接続と API キーの一括保存・削除（キーチェーン／Windows DPAPI 保護ファイルへ隔離） |
| | `POST /v1/connections/{id}/probe` | 疎通確認（結果は `last_checks` に記録） |
| | `PUT /v1/models/assignments` | 既定モデル割り当て（`context_length` 等の使い方設定を含む）と各プラグイン宣言モデル枠の保存 |
| | `GET /v1/usage?from=&to=` | 日・用途・コンパニオン・モデルごとの[使用量](design/models.md#6-使用量の記録と表示)。金額は分かる分だけを、実際の費用か目安かの区別を付けて返す |
| | `GET /v1/providers/{connection_id}/models` / `POST /v1/providers/describe-model` / `POST /v1/providers/voices` | モデル一覧・設定項目宣言（エンジン未起動）・話者一覧 |
| | `POST /v1/providers/install` / `DELETE /v1/providers/install` / `DELETE /v1/providers/models` | `model_lifecycle` 能力を持つプロバイダープラグイン（`ene-plugin-local-runtime` によるカタログ導入やローカル認可下の任意 GGUF 登録等）へのモデル導入・中止・削除 |
| **標準管理リソース（プラグイン委譲・型付き OpenAPI）** | `GET /v1/memories` / `PUT /v1/memories/{id}` / `DELETE /v1/memories/{id}` / `GET /v1/mind/{companion_id}` / `PUT /v1/mind/{companion_id}` | 有効中の記憶 `HostPlugin`（`memory.v1`）が管理するエピソード記憶・前提メモ・`Growth`・`Mind` の型付き参照・編集・削除（プラグイン無効時は `409 plugin_disabled`） |
| | `GET /v1/skills` / `GET /v1/skills/{name}` / `PUT /v1/skills/{name}` / `DELETE /v1/skills/{name}` | 有効中のスキル提供 `HostPlugin`（`skill.v1`）が管理する `SKILL.md` の一覧・取得・保存・削除 |
| | `GET /v1/schedules` / `PUT /v1/schedules/{id}` / `DELETE /v1/schedules/{id}` | 有効中の予定提供 `HostPlugin`（`schedule.v1`）が管理する単発・定期予定の一覧・保存・削除。`companion_id` で知らせるコンパニオンを選べる（省略すると、保存済みの予定は元の相手のまま、新しい予定は知らせる時点で一緒にいるコンパニオン） |
| | `GET /v1/audit` | 有効中の監査提供 `HostPlugin`（`audit.v1`）が記録したツール監査ログの参照 |
| **プラグイン管理** | `GET /v1/plugins` / `PUT /v1/plugins/{id}` / `POST /v1/plugins/install` / `DELETE /v1/plugins/{id}` | Host プラグイン（組み込み・外部追加の `remoc` 統一 Rust `HostPlugin`）の一覧・有効/無効化・宣言的 `SettingField` 設定保存・アーカイブ導入（外部実行ファイルやローカル MCP 子プロセスの導入、および `ene.approval` 無効化はローカル認可限定）・アンインストール |
| | `DELETE /v1/plugins/{id}/data` | 指定プラグインが保存しているデータ（`plugin_kv`・`plugin_index`・専用ディレクトリの会話由来と設定の両方）の原子的初期化・物理消去（任意の `?companion_id=` 指定可、無効中のプラグインにも有効） |
| | `POST /v1/plugins/{id}/action` | OAuth ログイン開始/完了（`mcp.login_start` / `mcp.login_finish`）やサードパーティ独自プラグインの拡張操作への JSON アクション窓口 |
| **履歴消去** | `POST /v1/history/erase` | ホストを止めずに進行中処理を停止し、単一 `rusqlite` トランザクション内でコア履歴と全プラグイン（無効中を含む）の `conversation` 区分データを一括物理消去して `PRAGMA wal_checkpoint(TRUNCATE)` を実行し、`history.erased` を同報。予定・承認ルール・監査ログ・利用者追加スキルなど[設定に区分したデータ](design/plugins.md#4-プラグイン専用ストレージ秘密情報確実な物理消去)は残す |

### エラー応答フォーマット

拒否された HTTP / WS 応答は、クライアントが利用者の言語で説明文を組み立てられるよう型付き `reason` を返します（英語の `message` はログと AI 向けであり、資格情報や私的記憶を含めません）。

```jsonc
{
  "error": {
    "reason": "changed_elsewhere",              // ErrorReason 列挙（snake_case）
    "message": "setting revision mismatch",     // 開発者ログ・AI 向け（画面には直接出さない）
    "field": "endpoint"                         // 任意：入力エラーの対象項目キー
  }
}
```

---

## 6. スキーマ自動生成とクライアントコード生成

HTTP（`/v1/*`）と Control WS（`/v1/ws/control`）の契約は、`ene-domain` / `ene-protocol` の Rust 型定義と `apps/ene-host` の `utoipa-axum` ルート定義を単一ソースとして自動生成します。

- **OpenAPI 3.1**（`schemas/openapi.json`）：全 HTTP オペレーション・エラー応答（`ErrorResponse`）・型付き ID パスパラメータに加え、`components.schemas` へ Control WS フレーム（`ClientControlFrame` / `ServerControlFrame`）も統合出力します。稼働中のホストは同じドキュメントを `GET /v1/openapi.json` で返します。
- **AsyncAPI 3.0**（`schemas/asyncapi.json`）：`/v1/ws/control` チャネル、送受信メッセージ、対応バージョン、`ControlCloseCode` と再接続規約を出力します。`components.schemas` は OpenAPI 3.1 と同一のスキーマを共有します。

```bash
# スキーマの再生成（DB・設定ファイルを開かずに即時出力）
just schemas

# Rust SDK（crates/ene-client-sdk/src/http/generated.rs）の再生成
just codegen
```

### 各プラットフォームからの利用

- **Rust（`crates/ene-client-sdk`）**：`tools/ene-codegen` が `schemas/openapi.json` から `HostHttpClient` の全エンドポイントメソッドを `ene-protocol` / `ene-domain` の実型へ直接バインドして生成します。Control WS（`ControlSession`）は `reqwest-websocket`（Native / WASM 互換）上で `ControlAuthMode::HelloOnly`、`split()`、UUIDv7 相関 `request()`、型付き `ControlClose` を提供します。
- **Web / スマホ PWA / React Native（TypeScript）**：`schemas/openapi.json` に `@hey-api/openapi-ts`（または `openapi-typescript` ＋ `openapi-fetch`）を通すことで、HTTP クライアント型・関数と Control WS フレームの判別共用体型を型重複なしで一括生成できます。
- **ネイティブモバイル（Swift / Kotlin）**：同じ `schemas/openapi.json`（OpenAPI 3.1）を Apple 公式 `swift-openapi-generator` や `openapi-generator`（Kotlin / Ktor）へそのまま入力できます。
