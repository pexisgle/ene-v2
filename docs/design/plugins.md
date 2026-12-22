# プラグイン拡張の設計

この文書では [用語集](../terms.md) と [全体アーキテクチャ](../architecture.md) を前提に、ホストとクライアントそれぞれのプラグインの仕組みと、追加できる機能をまとめます。
利用手順は [環境設定・権限・拡張](../features/setup.md)、操作の確認は [作業実行の設計](work.md)、端末能力と知覚は [クライアント設計](client.md) を参照してください。

## 基本方針

- **ホスト用とクライアント用は別物です。** ホスト用は「頭」と「手」、つまりコンパニオンの能力を増やし、クライアント用は「目」と「体」、つまりその端末でできることを増やします。保存場所・仕様・導入先をすべて分け、両方にまたがるパッケージは作りません。両者は既存の `端末能力` と知覚の報告だけでつながります。
- **標準があるものは標準に合わせます。** ツールは MCP、ハーネスは ACP の上位互換、フックは Claude Code の hooks と同じ「JSON を受け取り JSON を返すコマンド」です。
- **宣言で済むものにはコードを書かせません。** 既知の API 形式のプロバイダーや、モーション・3D オブジェクトなどの素材は `plugin.json` の宣言だけで追加できます。
- **サンドボックスは設けません。** 導入時に利用者が内容を確認して信頼する方式で、OpenClaw・VS Code・Claude Code と同じ水準です。

```text
 ┌── クライアント（各 PC で動くデスクトップ） ───────────────────┐
 │  目：その端末で見たものを解釈する                              │
 │  体：アバター・3D・エフェクト・常駐の振る舞い・端末のツール    │
 └──────┬─────────────────────────────────────────┘
        │ 知覚の要約（生データは端末に残る）／端末能力の申告と実行
        ▼
 ┌── ホスト（自分の PC・VPS・自宅サーバー。1 か所） ──────────────┐
 │  プロバイダー：LLM・埋め込み・読み上げ・音声認識の接続先          │
 │  ツール：手が使う道具（MCP）                                      │
 │  ハーネス：手そのもの（ACP ＋ `_ene/*` 拡張）                     │
 │  フック：処理の途中で受け取って加工・観察・反応する                │
 └──────────────────────────────────────────────┘
```

## ホストプラグイン

ホストのデータフォルダー（既定は OS 標準のデータ領域の `ene-host/`、`--state-dir` で変更）の `plugins/<id>/plugin.json` に置きます。
設定画面でフォルダーを選ぶと、クライアントがそれを zip にして送り、ホストが `plugins/<id>/` に展開して導入します。リモートのホストにも入れられます。展開はアクターの外で行い、フォルダーの外へ出るパス、リンク、32 MiB を超える zip、展開して 128 MiB またはファイル 2,000 個を超えるものは断ります。入れ替えたプラグインは無効になり、その MCP サーバーへの許可は消えます。有効にした状態で送ることはできません。フォルダーを直接置いた場合も起動時と設定の読み込み時に見つけますが、利用者が有効にするまでは無効のままです。有効・無効はどの端末の設定画面からでも切り替えられ、変更すると動いている子プロセスは止まり、次の呼び出しで起動し直します。

本体に組み込んだプロバイダーはプラグインとしては扱わず、接続の `adapter` で選びます。

| `adapter` | 接続先 |
| --- | --- |
| `openai` | OpenAI の API。モデルごとに Responses API と Chat Completions のどちらを使うかを Rig のカタログで決める（GPT-6 系は Responses）。URL を変えても OpenAI と同じ API を返すプロキシとして扱う |
| `openai-compatible` | OpenAI のプロトコルを話すほかのサーバー（Ollama・vLLM など）。使う API は `options` の `api` で選ぶ（`chat` が既定、`responses` も可）。設定画面では「API」の選択欄で切り替える |
| `openrouter`・`anthropic`・`gemini` | 各社の API |
| `sakura` | さくらの AI Engine（読み上げは VOICEVOX 互換の `/tts/v1`） |
| `voicevox` | VOICEVOX エンジン |
| `raw` | 16 kHz WAV を POST して文字列を受け取る音声認識サーバー（`options` の `path`、既定は `/asr`） |
| `local` | ホストが導入・起動する llama.cpp / whisper.cpp（[ローカル推論ランタイム](local-models.md)）。接続先は固定の `local://ene` |
| `plugin` | プラグインの子プロセス（接続の `plugin_id` と `provider` で指定） |

```jsonc
{
  "id": "acme",                // 英小文字・数字・ハイフン。フォルダー名と同じ
  "name": "Acme",
  "version": "1.0.0",
  "description": "Acme の音声と調査エージェント",
  "providers": [
    // 宣言だけ：既知の API 形式（openai / anthropic / gemini / voicevox）
    { "id": "acme-llm", "name": "Acme", "kinds": ["llm", "embedding"], "api": "openai",
      "endpoint": "https://api.acme.ai/v1", "signup_url": "https://acme.ai/keys" },
    // 独自 API は子プロセスで実装する。読み上げを一文ずつ受け取るなら streaming_tts
    { "id": "acme-tts", "name": "Acme 音声", "kinds": ["tts"], "command": ["./acme-tts"],
      "streaming_tts": true }
  ],
  "mcp_servers": { "acme": { "command": ["./acme-mcp"], "env": { "ACME_MODE": "fast" } } },
  "agents": [{ "id": "acme-agent", "name": "Acme 調査", "command": ["./agent"] }],
  "hooks": { "perception": [["./mask"]], "before_speech": [["./tune"]], "after_tool": [["./log"]] }
}
```

`kinds` は `llm`・`embedding`・`tts`・`stt` から選びます。各プロバイダーは `api` か `command` のどちらか一方を持ちます。`api` の `openai` は OpenAI のプロトコルを話す独自サーバーを表し、接続の `adapter` は `openai-compatible` になります。
`command` は配列で、先頭がプラグインフォルダーからの相対パス（`./` などで始まる、`..` は不可）か、パスを含まないコマンド名（ホストの実行ファイルの隣、次に PATH から探す）です。OS ごとに分ける場合は `{"windows": [...], "linux": [...], "macos": [...]}` と書きます。
子プロセスはプラグインフォルダーで起動し、ホストのプロセスグループまたは Job Object の下で動き、ホストの終了とともに回収されます。プラグインのコードが各 OS で動くかは作者の責任で、MCP サーバーと同じ慣習（OS ごとのバイナリ、または `uvx`・`npx` などのランタイム）に従います。
`streaming_tts` は任意で、既定は false です。読み上げのプロバイダーがこれを true にすると、ホストは一文ごとの `synthesize` ではなく、発話全体を一つの `synthesize/open` のセッションで読み上げます（下記）。

`mcp_servers` は有効な間、ホストの作業に stdio の MCP サーバーとして加わります。`agents` は設定画面のプリセットに並び、選ぶとその ACP エージェントを動かす接続（種類 `AGENT`）になります。
手動で登録した MCP 接続とプラグインの MCP サーバーは、ホストの中で一つの一覧（受け手 `mcp/<接続 ID>` と `plugin/<プラグイン ID>.<サーバー名>`）として扱います。呼び出しの直前には、ツールの一覧を作ったときのサーバー（manifest・設定・有効かどうか）と今のサーバーが同じかを確かめ、変わっていれば呼び出しません。

#### プラグインの設定（`user_config`）

API キーや接続先のように利用者が決める値は、`user_config` に宣言します。設定画面は宣言から入力欄を作り、値を `${user_config.<キー>}` として `mcp_servers` の `env` と `command` に埋め込みます。

```jsonc
"user_config": {
  "provider": { "title": "検索サービス", "choices": ["mwmbl", "brave"], "default": "mwmbl", "required": true },
  "api_key":  { "title": "API キー", "sensitive": true }
},
"mcp_servers": { "search": { "command": ["ene-web-search"],
  "env": { "PROVIDER": "${user_config.provider}", "API_KEY": "${user_config.api_key}" } } }
```

- キーは英小文字・数字・`_`。`default` は `choices` の一つでなければならず、`sensitive` は `choices` とも `default` とも併用できません。宣言していないキーの参照は manifest の誤りです。
- `sensitive` の値は OS のキーチェーン（`plugin/<ID>/<キー>`）に保存し、設定画面へは「設定済みかどうか」だけを返します。キーチェーンを読むのは MCP サーバーを起動するときだけです。秘密の値は `env` にだけ埋め込めます（`command` に書くと manifest の誤り。コマンドラインはほかのプロセスから見えるため）。
- `required` の値が未入力のプラグインは、理由を設定画面に出し、MCP サーバーを起動しません。
- 値を変えると、そのプラグインへの許可（「常に許可」と「この作業の間は許可」）と確認待ちのカードは取り消され、MCP サーバーは新しい値で起動し直します。
- ホストが保存するのは、利用者が決めたこと（有効かどうかと設定の値。秘密の値は「保存した」という目印だけ）です。名前や設定項目などの宣言は、使うたびにフォルダーの `plugin.json` から読みます。フォルダーがなくなったプラグインの記録は、次にホストを起動したときに消えます。

形は MCPB（旧 DXT）の `user_config` に合わせました。比べたほかの方式は、VS Code の `inputs`（起動のたびに入力を求める。秘密を保存しない代わりに常駐サーバーと相性が悪い）、Goose の `env_keys`（キーリングに保存するが選択肢や説明を持てない）、Claude Code の `.mcp.json` の環境変数展開（利用者が自分で環境変数を用意する必要がある）です。MCPB の形は秘密の保存・選択肢・説明を一つの宣言で持て、既存の MCPB 拡張の manifest とも対応が取りやすいため選びました（選択肢 `choices` は ene で足したもの）。

#### 同梱のホストプラグイン

ホストの実行ファイルと同じ場所の `host-plugins/` に置いたものは同梱のホストプラグインです。状態フォルダーの `plugins/` と同じ処理で読み込み、違いは置き場所が読み取り専用であることだけです（同じ ID の取り込みと削除はできない）。同梱のプラグインは利用者が有効にするまで動きません。`command` の先頭がパスを含まない名前のときは、まずホストの実行ファイルの隣を、次に PATH を探します。同梱の例は [Web 検索](../../host-plugins/web-search/) です。

| 種類 | 追加できるもの | 仕組み |
| --- | --- | --- |
| プロバイダー | LLM・埋め込み・読み上げ・音声認識の接続先 | 既知の API 形式は宣言だけ。独自 API は子プロセス（下記） |
| ツール | 「手」が使う道具 | 同梱した MCP サーバー。既存の MCP サーバーもそのまま使える |
| ハーネス | 「手」の進め方そのもの | ACP の上位互換（下記） |
| フック | 処理の途中での加工・観察・反応 | イベントの JSON を標準入力で受け取り、判断の JSON を標準出力に返すコマンド |

### プロバイダーの子プロセス

標準入出力の改行区切り JSON-RPC 2.0 で通信します（MCP の stdio と同じ形）。子プロセスは (プラグイン, プロバイダー) ごとに一つ起動し、複数の接続で使い回します。
そのため各リクエストの `params` には `provider` と `connection: {endpoint, credential, options}` が入ります。API キーはホストが保管し、呼び出しのたびにこの形で渡します。
取り消しやタイムアウト（180 秒）ではホストが `$/cancelRequest` を送ります。子プロセスからホストへのリクエストには `-32601` を返します。

| メソッド | `params`（共通部分を除く） | 結果 |
| --- | --- | --- |
| `models/list` | なし | `{models: [{id}]}` |
| `generate` | `model`、`messages`、`tools`、`max_tokens` | `{text, tool_calls: [{id, name, arguments}], stop, usage: {input_tokens, output_tokens}}` |
| `synthesize` | `model`、`voice`、`text`、`speed`、`params`（コンパニオンの声の設定。保存された JSON をそのまま渡す） | `{audio}`（base64 の WAV） |
| `synthesize/open` | `model`、`voice`、`speed`、`params` | `{}`（`synthesize/end` を受け取ってから） |
| `transcribe` | `model`、`audio`（base64 の 16 kHz WAV）、`language` | `{text}` |
| `embed` | `model`、`inputs`、`dimensions` | `{vectors}` |

`messages` はよくあるチャット形式です。`role` は `system`・`user`・`assistant`・`tool` で、`user` の `content` は `{type: "text", text}` と `{type: "image", media_type, data}` の配列、`assistant` は `content` と `tool_calls`、`tool` は `tool_call_id`・`name`・`is_error`・`content` を持ちます。
生成の途中経過は `generate/delta` 通知 `{request, text}` で送ります。`request` は元のリクエストの `id` です。`stop` が `"length"` なら長さ切れとして扱います。

`synthesize/open` は読み上げのセッションで、`streaming_tts` を宣言したプロバイダーだけが使われます。ホストはこのリクエストを発話の間ずっと開いたままにし、文ができるたびに `synthesize/text` 通知 `{request, text}` で届け、発話の終わりに `synthesize/end` 通知 `{request}` を送ります。`request` は開いたリクエストの `id` です。子プロセスは音声を `synthesize/audio` 通知 `{request, pcm, rate}` で返します。`pcm` は 16 ビット little-endian モノラルの PCM を base64 にしたもので、長さは偶数、`rate` は 8000〜192000 の標本化周波数です。
子プロセスは `synthesize/end` を受け取ったら、それまでの音声をすべて送ってから結果 `{}` を返します。ホストは結果を受け取るまでに届いた音声をすべて再生します。取り消しはほかの呼び出しと同じ `$/cancelRequest` で、セッションのタイムアウトだけは長く、600 秒です。セッションを開けなかったとき、または `streaming_tts` のないプロバイダーでは、これまでどおり一文ごとの `synthesize` で読み上げます。

### ハーネス：ACP ＋ `_ene/*` 拡張

ハーネスは ACP（Agent Client Protocol）と同じメソッドで動きます。ホストはクライアント側、ハーネスはエージェント側です。

- ホスト → ハーネス：`initialize`、`session/new`、`session/prompt`、`session/cancel`
- ハーネス → ホスト：`session/update`（進捗・本文・ツール呼び出しの報告）、`session/request_permission`（ene の承認につながる）

ハーネスは接続（種類 `AGENT`）として登録し、作業の依頼ごとに起動します。作業フォルダーは接続の `cwd`、空ならホストの `work/` です。対応していれば `session/load` で前回のセッションを続けます。

次の二つは設計のみで、まだ実装していません。
`session/new` では、ホストの組み込み作業ツール・MCP プラグイン・`端末能力` を一つの MCP サーバーとしてハーネスへ渡します。ハーネスからのツール呼び出しは、すべて ene の承認を通ります。
自作のハーネスは、ACP が認める拡張メソッドの形でホストの機能も使えます。ハーネスは `initialize` で `_meta.ene` を宣言した場合にだけこれらを呼べます。

| メソッド | 内容 |
| --- | --- |
| `_ene/generate` | コンパニオンの作業用モデルで生成する。ハーネスが API キーを持つ必要はない |
| `_ene/memory/search` | コンパニオンの記憶を検索する |
| `_ene/skills` | 依頼に関係するスキル記憶を取得する |
| `_ene/report` | 「頭」へ途中経過を伝え、会話で報告させる |

外部の ACP エージェントは拡張を使わない「機能を絞ったハーネス」としてそのまま動きます。利用規約で API を直接呼べないサービスを、その枠の中で使う選択肢として扱います。

### フック

| イベント | 受け取るもの | 返せるもの |
| --- | --- | --- |
| `perception` | `observation`・`interpretation` | 置き換えた `observation`・`interpretation`（個人情報の除去）。`observation` を空にするとその知覚を捨てる |
| `before_speech` | `companion_id` | `{"speed": 1.2}`（0.5〜2 に丸める） |
| `before_tool` | `companion_id`・`tool`・`receiver`・`arguments`（正規化済み・読み取り専用） | `{"deny": "理由"}` で拒否。`allow` などほかの項目は無視され、承認の前に動くのでルールを緩めることもカードを省くこともできない |
| `after_tool` | `companion_id`・`tool`・`failed` | なし（観察のみ） |
| `activated`・`conversation_finished` | `companion_id`、終了時は最後の発話 `text` | `{"say": "本文"}` でキャラクターに話させる |

入力には常に `event` が入ります。複数のフックは導入順に動き、同じ項目は後の答えが優先します。
フックの失敗・タイムアウト（5 秒）・空の答えは無視して処理を続けます。会話ログや記憶の本文はフックから変更できません。

## クライアントプラグイン

設定画面から取り込むと、デスクトップのデータフォルダー（既定は OS 標準のローカルデータ領域の `ene/`、`--config-dir` で変更）の `plugins/<id>/` に複写され、有効になります。そこへ直接置いたフォルダーは、設定画面で有効にするまで動きません。
実行ファイルと同じ場所の `plugins/` に置いたものは同梱扱いで、無効にするまで動きます。`"enabled_by_default": false` を書いた同梱のプラグインは、利用者が有効にするまで動きません（`downloads` も取得しません）。設定画面は、有効にする前に何を取得するか（名前・版・大きさ）、見せるライセンス、ツールの結果が作業モデルの提供元へ送られることを並べます。同梱の例は [画面操作](../../plugins/computer-use/) です。`ene-client --plugin <フォルダー>` はその起動の間だけ、複写せずにそのフォルダーを動かします（開発用）。
クライアントは組み込みの JavaScript エンジン（QuickJS）でプラグインを動かすため、同じプラグインが Windows と Linux で同じように動きます。
スマホは別のクライアントとして作るため、このプラグインの対象外です。

```jsonc
// plugins/party/plugin.json
{
  "id": "party",               // 英小文字・数字・ハイフン
  "name": "パーティー",
  "version": "1.0.0",
  "main": "main.js",           // 既定は main.js
  "enabled_by_default": true,  // 同梱のときだけ効く。偽なら有効にするまで動かない
  // 任意：OS 機能を足すネイティブ拡張
  "native": { "windows": "native/party.dll", "linux": "native/libparty.so" },
  "motions": { "wave": "motions/wave.vrma" }
}
```

```js
// plugins/party/main.js
export function start(ene) {
  ene.tools.register({
    name: "celebrate",
    description: "手を振ってお祝いする",
    run: async (args, { companion }) => {
      ene.avatar.motion("wave", { character: companion });
      ene.avatar.expression("happy", { character: companion });
      return { done: true };
    },
  });
  ene.on("touch", ({ character }) => ene.avatar.expression("surprised", { character }));
}
```

| 領域 | API | 内容 | 状態 |
| --- | --- | --- | --- |
| アバター | `ene.avatar.expression(name)`・`motion(name, {loop})`・`lookAt({yaw, pitch})` | 表情・モーション（`motions` に宣言したもの、または同梱のもの）・視線。どれも `{character}` で対象を選び、省くとこの端末の全キャラクター | 実装済み |
| ツール | `ene.tools.register({name, description, parameters, confirm, dialogue, run})` | コンパニオンが使えるツールを `端末能力` として申告する。`run(args, {companion})` の戻り値（Promise 可）が結果になる。`confirm` なら承認が要り、`dialogue`（既定 true）が偽なら作業からだけ使える | 実装済み |
| 目 | `ene.perception.interpret(fn)` | 見守りの観測 `{application, title, idle}` を受け取り、`{observation, interpretation}` を返す。返したものだけがホストへ送られる | 実装済み |
| イベント | `ene.on(name, fn)` | `touch`（クリック。`{character, region}`）・`drag`（持ち上げと着地。`{character, active}`）・`frame`（毎秒 30 回。`{dt}`）・`lock`（`{locked}`、Linux）。戻り値の関数を呼ぶと止まる。前面ウィンドウは見守りを許可したときだけ `ene.perception.interpret` に届く | 実装済み |
| その他 | `setTimeout`・`clearTimeout`・`console`・`ene.plugin.{id, dir}`、`./` で始まるモジュールの `import` | | 実装済み |
| シーン | `ene.scene.add(model, options)`・`emit(options)`・`set(id, options)`・`remove(id)` | `add` はプラグインのフォルダーにある glTF（`.glb`/`.gltf`）を、`emit` はパーティクルをキャラクターの骨に付け、ID を返す（下記）。プラグインが止まると消える | 実装済み |
| 発話 | `ene.speak(text, {character})` | キャラクターに話させる。ホストがそのキャラクターの声で読み上げるだけで、会話の履歴には残らず、LLM も見ない。`character` を省けるのは、この端末のキャラクターが 1 人のときだけ | 実装済み |
| MCP | `ene.mcp.guard(server, fn)`・`ene.mcp.on(server, "result", fn)` | `guard` はそのサーバーへの呼び出しの直前 `(tool, args)` で呼び、例外・時間切れ・停止中は実行させない。`on` は結果を `(tool, args, result)` で見るだけで、変えられない（下記） | 実装済み |
| 端末 | `ene.desktop.ownsProcess(pid)`・`ene.desktop.awaitingUser()` | 相手のプロセスが ene 自身か（ene が起動した子プロセスを含む）、承認カード・設定・初回のセットアップを表示中かを確かめる。窓が変わるたびに状態から計算し直す | 実装済み |
| 前面の操作 | `ene.desktop.play({pid, window_id, front, steps})` | 本物のマウスとキーで、前面の窓を操作し、`{text, picture}` で解決する Promise を返す。Windows だけにあり、ほかの環境では `undefined`。相手・前面・入力の直前の確認は Rust で行う（[画面操作](computer-use.md#前面で操作するplay)） | 実装済み |
| ネイティブ拡張 | `ene.native.call(name, args)`・`ene.native.on(event, fn)` | 同梱したネイティブ拡張の関数を呼び、イベントを受け取る（下記） | 実装済み |

`main` のモジュールは `start(ene)` を書き出します。ツールは `start` の中で登録し、`start` が終わった時点の一覧をホストへ申告します。
`端末能力` の名前は `plugin.<プラグイン ID>.<ツール名>` で、スキーマにはプラグインのフォルダー全体のダイジェストが入ります。プラグインを書き換えると別の受け手になり、承認はやり直しになります。
許可は `plugin.<プラグイン ID>`（`group`）単位で、1 つのスイッチでそのプラグインのツールすべてを許可します。どのツールも `immediate` で、ホストとの接続が切れたらすぐ終わります。

`run` が返した値に `picture`（`ene.desktop.play` が返した、Rust が持つフレームへの不透明なハンドル）が入っていれば、クライアントはそのフレームを呼び出しの画像として取り出し、残りを JSON の結果にします。知らないハンドルは無視し、使わなかったフレームは最新の 1 枚だけを残すので、たまりません。操作と確認を 1 回の呼び出しで済ませるための仕組みです。

`plugin.json` の `mcp_servers` に書いた MCP サーバーのツールも、同じ名前の付け方で申告します。

```jsonc
"mcp_servers": {
  "cua": {
    "command": ["./bin/cua-driver", "mcp"],  // ./ はプラグインのフォルダーの中
    "env": { "CUA_DRIVER_RS_TELEMETRY_ENABLED": "false" },
    "when": ["windows", "linux-x11"],          // 省くとどこでも。ほかに macos・linux・linux-wayland
    "tools": {                                 // 申告するツール。ほかのツールは呼ばない
      "list_windows": {},                      // `{}` はサーバーが宣言したとおりに申告する
      "click": {
        "description": "…",                    // サーバーの説明を置き換える（省略可）
        "arguments": {                         // 書くと、この引数だけを申告する
          "pid": "…",                          // その引数の説明を置き換える
          "x": null                            // null はサーバーの説明のまま
        }
      }
    },
    "exclusive": true,                         // 呼び出しを 1 つずつ順番に行う
    "max_line_chars": 400                      // 結果の 1 行の長さの上限（文字）。省くとそのまま
  },
  "wayland": { "command": ["${download:computer-use-linux}/computer-use-linux", "mcp"],
               "when": ["linux-wayland"], "tools": { "list_windows": {} },
               "exclusive": true, "max_line_chars": 400 }
}
```

- サーバーはプラグインと一緒に起動し、プラグインと一緒に止まります。起動できなければプラグインは動きません。
- `tools` は、サーバーのツールのうち何を申告するかをツール名ごとに書きます。`{}` はサーバーが宣言したとおりに申告し、`description` はサーバーの説明を置き換え、`arguments` を書くとその引数だけを申告します（`null` はサーバーの説明のまま）。書いた順ではなく名前順に並ぶので、申告は毎回同じになります。
- 引数の形はサーバーが申告した `inputSchema` から作ります。名前を書いた引数だけを残し、型・`enum`・範囲はサーバーのまま、`required` は残った引数だけに絞り、`additionalProperties` を false にします。書いた引数をサーバーが宣言していないとき、サーバーが必須にしている引数を申告しないとき、`anyOf` や `$ref` のように引数をまとめて扱う書き方と両立しないときは、**そのツールを申告せず**、理由をログに残します（失敗するしかないツールをモデルに見せないため）。
- 申告していない引数で呼ばれたら、`guard` より前にその場で断り、断った引数と申告している引数を伝えます。モデルは形にない引数を作れてしまうので、引数を黙って落として実行することはありません（承認した引数と実行する引数は必ず同じ）。
- `${data}` は、そのプラグインだけのデータフォルダー（クライアントのデータフォルダーの `plugins-data/<プラグイン ID>/`。起動したときに作る）に置き換わります。サーバーの設定や状態の置き場所を `env` で指定し、利用者が自分で入れた同じプログラムと混ざらないようにします。`command` でも使えます。`${download:<名前>}` と `${data}` 以外の `${…}` は、そのままサーバーへ渡さず、起動できない理由にします。
- MCP のツールは作業でだけ使え（`dialogue` ではない）、サーバーが `readOnlyHint` を申告したものだけ確認なしで動きます。ツールの名前が JavaScript のツールやほかのサーバーと重なったら、そのプラグインは動きません。
- 結果は `{"text": …}`（60 KiB まで。超えた分は省いたと伝える）で、最初の画像は大きさを変えずに JPEG にしてホストへ送ります。一辺が 1568 ピクセルを超える画像は送らず、その旨を文字で伝えます。
- `max_line_chars`（省略可。80〜100,000 文字。範囲の外は起動できない理由にします）を書くと、結果の文字を 1 行ずつ、ホストへ送る前にその文字数まで縮めます。行は `\n` だけで区切り、`\r` は行の中身としてそのまま残します。上限を超えた行は、先頭の `max_line_chars` 文字と、省いた文字数を書いた ` …[N chars omitted]` にし、末尾が部品の閉じ（`… actions=[invoke]]`）なら最後の 80 文字も残します。要素の一覧では、開いている文書の全文が 1 つの部品の値として 1 つの行に入るため、これがないと後ろに並ぶタブやボタンがモデルに届きません（[画面操作](computer-use.md)）。縮めるのは結果の文字だけで、引数・画像・承認はそのままです。
- 呼び出した後に答えがないまま止まったとき（取り消し・60 秒の時間切れ・サーバーの停止）は、結果を「わからない」として返します。
- `exclusive` を付けたサーバーの呼び出しは、1 つずつ届いた順に行います。
- `ene.mcp.guard(server, fn)` はそのサーバーへの呼び出しの直前に `(tool, args)` で呼びます。例外を投げる、時間切れになる、プラグインが止まっている、のいずれかなら実行しません。`args` は凍結した複製なので、**承認した引数と実行する引数は必ず同じ**になります。`ene.mcp.on(server, "result", fn)` は結果を `(tool, args, result)` で見るだけで、結果は変えられません。
- サーバーが落ちたら、実行中だった呼び出しは「わからない」として終え、やり直しません。次の呼び出しで起動し直し（1 秒・2 秒・4 秒…と間を空け、上限あり）、ツールの一覧を申告し直します。短い間に何度も起動に失敗したら、そのプラグインは使えないものとして申告から外し、設定画面に理由を出します。
- サーバーが `tools` に書いたツールを 1 つも申告できなかったら（名前が違う版を入れたとき、引数が合わないときなど）、黙って何も申告しないままにせず、理由を設定画面に出します。

`downloads` は、プラグインを有効にしたときに取得するプログラムを宣言します。必要なサーバーの分だけを、クライアントのデータフォルダーの `downloads/<プラグイン ID>/<名前>/<版>/` に置きます（同梱のフォルダーには書きません）。大きさと SHA-256 が合ったものだけを使い、合わなければ何も使いません。`${download:<名前>}` はそのフォルダーに置き換わります。`.zip` と `.tar.gz` は展開し、そうでないものは URL の最後の部分をそのままファイル名にして置きます（`command` にはその名前まで書きます）。この環境に合う版がないプラグインは使えないものとして、理由を設定画面に出します。

```jsonc
"downloads": {
  "cua-driver": {
    "version": "0.73.1",                       // 版を固定する
    "license": "LICENSE-cua-driver.txt",       // 有効にする前に見せるライセンス
    "windows-x86_64": { "url": "https://…", "sha256": "…", "size": 67108864 },
    "linux-x86_64": { "url": "https://…", "sha256": "…", "size": 0 }
  }
}
```


描画はすべて ene のレンダラー（wgpu）が行い、プラグインは素材と命令を渡すだけなので、OS による違いはありません。重い計算はシェーダーで行います。
JavaScript は本体のプロセスで、プラグインごとのスレッドと QuickJS のランタイム（メモリ上限 64 MiB）で動きます。1 回の同期的な実行が 1 秒を超えると例外で止め、呼び出しは失敗として扱うので、プラグインの誤りで本体が落ちたり固まったりすることはありません。

### シーン

どちらも `{character, bone, offset}` で場所を選びます。`bone` は `head`・`rightHand` などの VRM の骨名で、省くと足元です。`offset` は骨からの位置（m）です。`set` は指定した項目だけを変え、`duration`（秒）を付けると今の場所からなめらかに動きます（別の骨へはすぐに移ります）。毎フレームの細かい動きは `ene.on("frame")` で書けます。

| 項目 | `add`（glTF） | `emit`（パーティクル） |
| --- | --- | --- |
| 形 | `rotation`（XYZ の角度、度）・`scale`・`spin`（XYZ の毎秒の回転、度） | `size`（直径 m。数か `[生まれたとき, 消えるとき]`）・`color`（0〜1 の `[r, g, b, a]` か、その組） |
| 動き | 骨に付いて動く | `rate`（毎秒の数）・`burst`（最初にまとめて出す数）・`lifetime`（秒）・`speed`（m/秒）・`direction`・`spread`（度）・`gravity`（m/秒²） |
| 上限 | 1 キャラクターに 32 個 | 1 キャラクターに 16 個、1 つにつき 512 粒 |

`emit` の `shader` には、フォルダーにある WGSL ファイルを指定できます。ファイルには `fn shade(p: Particle) -> vec4f` だけを書き、各粒の色（sRGB、透明度は掛けない）を返します。`p` には `uv`（粒の中の位置 0〜1）・`color`・`age`（0〜1）・`seed`（粒ごとの乱数）・`time`（秒）が入ります。誤りがあると `emit` が例外を投げ、描画では丸い粒に戻ります。

```wgsl
fn shade(p: Particle) -> vec4f {
    let star = max(0.0, 1.0 - abs(p.uv.x - 0.5) * abs(p.uv.y - 0.5) * 40.0);
    let blink = 0.5 + 0.5 * sin(p.time * 8.0 + p.seed * 6.28);
    return vec4f(p.color.rgb, p.color.a * star * blink);
}
```

### ネイティブ拡張

組み込みの JavaScript でできないこと（グローバルな入力イベント、特定アプリや機器との連携、重い処理）は、Rust・C・C++ などで作った `.dll`/`.so` で足します。Godot の GDExtension や Node の N-API と同じく、ene が決めた小さな C の窓口だけを使い、QuickJS には触れません。そのため QuickJS の更新で作り直す必要はありません。

```c
#define ENE_EXTENSION_ABI 1
typedef struct EneHost {
    uint32_t abi;
    void *context;
    /* ene.native.on のハンドラーへイベントを送る。どのスレッドから呼んでもよい */
    void (*emit)(void *context, const char *event, const char *json);
} EneHost;
typedef struct EneExtension {
    uint32_t abi;
    /* ene.native.call(name, args) を処理する。*result に JSON（0 以外を返すときはエラー文）を置き、
       free_result で解放されるまで拡張が持つ */
    int32_t (*call)(const char *name, const char *args, char **result);
    void (*free_result)(char *result);
    void (*shutdown)(void); /* 省略可 */
} EneExtension;
const EneExtension *ene_extension_init(const EneHost *host);
```

ネイティブ拡張は、ene が管理する拡張用プロセス（`ene-client --native-extension <ライブラリ>`）に読み込まれます。VS Code の Extension Host と同じ方式です。`ene.native.call("echo", {...})` は拡張の答えで解決する Promise を返し、`ene.native.on("pong", fn)` は拡張が `emit` したイベントを受け取ります。中継は ene が標準入出力の JSON 行で行うので、作者がプロセスや通信を意識する必要はありません。
拡張用プロセスはプラグインごとに一つで、最初の呼び出しで起動します。拡張が落ちると処理中の呼び出しは失敗し、本体は動き続け、次の呼び出しで起動し直します。`call` は一つずつ順に処理されるため、時間のかかる処理は拡張の中でスレッドに移し、結果を `emit` で返します。呼び出しは 1 回あたり数十マイクロ秒かかるため、OS イベントや機器の操作に使い、毎フレームの処理は JavaScript かシェーダーで行います。

OS ごとの違いは拡張の中で吸収します。Rust なら入力イベントやウィンドウ操作の各 OS 対応をまとめたクレートを使い、同じソースを OS ごとにビルドするのが簡単です。例は [native-echo](../../plugins/examples/native-echo/) にあります。

プラグインが自分の判断で行う演出には承認をかけません。コンパニオンがツールとして呼ぶ場合はほかの体の能力と同じ扱いで、プラグインが `confirm: true` を宣言したツール（キー入力やファイル削除など）は毎回 [操作の確認](work.md#操作の確認) の対象にします。
今の OS 用のネイティブ拡張がないプラグインでは `ene.native` が `undefined` になります。
