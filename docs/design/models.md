# モデルとプロバイダーの設計

> **ステータス: 未実装（目標とする設計）**　ここに書くのは ene の理想の姿で、クレート名・API・画面は現行のコードにまだ存在しないものを含みます。現在の動作はソースコードとテストを確かめてください。

この文書では、ene が使うモデルの能力抽象、9 役割固定の廃止とプラグイン宣言による用途割り当て、設定の 3 層構造、およびプロバイダーのプラグイン化を定めます。
ローカル推論ランタイムの詳細は [ローカル推論ランタイムの設計](local-models.md)、プラグイン契約は [プラグイン拡張の設計](plugins.md) を参照してください。

---

## 1. 基本 4 モダリティとプラグイン宣言モデル用途（9 役割固定の廃止）

従来の 9 種固定の `ModelSelection.Role` を廃止し、コア（`ene-host-kernel`）が知るのは 4 つの基本モダリティの呼び出し機能だけに絞ります。

| 基本モダリティ | コアが提供する機能 | 既定の持ち方 |
| --- | --- | --- |
| `Language` | チャット生成（ストリーミング＋ツール呼び出し＋画像入力） | ホスト既定 1 件（必須）＋ コンパニオン上書き可（加えてホスト共通の任意判定枠 `decision` を設定可） |
| `Embedding` | テキスト埋め込みベクトル生成 | ホスト既定 1 件（任意） |
| `Stt` | 16 kHz PCM からの音声認識（転写） | ホスト既定 1 件（任意） |
| `Tts` | テキストからの音声合成（文単位ストリーム / 24 kHz PCM 出力） | ホスト既定 1 件（任意）＋ コンパニオン上書き可 |

### ホスト共通の判定枠（`decision`）とプラグイン宣言用途枠（`model_slots`）
対話や本格作業に高性能モデルを使いつつ、裏側で頻繁に走る安全確認やイベント選別だけを高速・安価な軽量モデル（軽量クラウド LLM や常駐ローカル小規模モデル・カスタム GGUF 等）へまとめて逃がせるよう、ホスト共通の任意枠として **`decision`（Decision Model）** を設けます。
さらに各 Host プラグインは自分の `PluginDescriptor.model_slots` で個別の用途枠と既定フォールバック先（`fallback: "decision"` 等）を宣言でき、使わないプラグインを外せばその個別設定欄も設定画面から自然に消えます。

| 宣言元 | 用途枠 ID | モダリティ | 未設定時のフォールバックと主な用途 |
| --- | --- | --- | --- |
| コア（共通判定枠・任意） | `decision` | `Language` | ホスト既定 `Language`。安全確認・MCP 分類・見守りや各種 `Stimulus` 選別など、裏側の軽量判定が共通参照する Decision Model 枠（既定で最小 reasoning・短出力） |
| コア（任意機能） | `dialogue.quick_reply`（オフ可） | `Language` | オフ、または有効時に未設定ならコンパニオン対話 → ホスト既定 `Language` |
| `ene-plugin-approval` | `approval.decision` | `Language` | `decision` → ホスト既定 `Language`。静的ルール通過後の Auto判断LLM（ポリシー＋直前観測参照）と MCP ツールの 3 段階リスク自動分類に使う |
| `ene-plugin-perception` | `attention.triage` | `Language` | `decision` → ホスト既定 `Language`（画像添付時に非対応モデルなら上位へフォールバック。`local_only` の観測ではローカルの接続だけを使う）。画面見守り（`presence.observation`）・`Node` イベント（`node.event`）・時間経過等の `Stimulus` 選別に使う |
| `ene-plugin-work` | `work.standard`（コンパニオン上書き可） | `Language` | コンパニオン対話 → ホスト既定 `Language` |
| `ene-plugin-work` | `work.light` / `work.deep` | `Language` | `work.standard` → ホスト既定 `Language` |
| `ene-plugin-memory` | `memory.reflection` | `Language` | コンパニオン対話 → ホスト既定 `Language`。バックグラウンドの `on_compact`（記憶・心の整理）と長期熟成に使う |

- コアのモデル呼び出し窓口は実行優先度（`interactive` / `work` / `background`）を受け取り、同時処理数 1（`-np 1`）のローカル推論等で対話（`interactive`）が発生した際に背景整理や選別（`background`）を譲歩させられるようにします（ツール実行前の安全確認は作業を止めない `work` 優先度、イベント選別は `background` 優先度で呼び出します）。また `Embedding` 呼び出しは用途（`query` / `document`）を受け取り、ベクトル空間識別子を返します。
- `decision` および `fallback: "decision"` を持つ判定・選別枠は合否や分類を即座に返す用途であるため、既定で推論オフ（最小 reasoning / ローカル推論の `-rea off`）および短い出力上限で呼び出します（割り当ての `ModelAssignment.settings` で変更可）。

### 解決規則（単一の純粋関数）
1. 要求された `slot` について、コンパニオンの上書き（許可された枠のみ）→ ホスト設定の順に探します。
2. 未設定なら、その `slot` が宣言した `fallback` チェーン（例：`approval.decision → decision → ホスト既定 Language`）を順に辿り、最終的に該当モダリティのホスト既定へ到達します。画像入力（`blob_ids`）を伴う呼び出しで途中の割り当てモデルが画像非対応の場合は、そのままチェーン上位の画像対応モデルへフォールバックします（テキストのみのイベント選別や安全確認は画像非対応の軽量判定モデルでもそのまま処理できます）。
3. `local_only` の付いた呼び出し（「ローカル軽量モデルで見守る」の観測）は、チェーンのうちローカルの接続だけを候補にし、なければ「使えるモデルなし」を返します。クラウドのモデルへは移りません（[見守り方式](client.md#2-知覚目能動イベントと汎用-watch)）。
4. 利用者はホスト既定の `Language` モデルを 1 つ設定するだけで全機能が直ちに動き始め、さらに Decision Model（`decision`）を 1 つ追加するだけで安全確認とイベント選別の両方をまとめて軽量化できます（必要な場合のみ `approval.decision` と `attention.triage` を別モデルへ個別上書きできます）。

---

## 2. プロバイダーのプラグイン化（クラウドもローカルも同じ契約）

モデルの通信プロトコル実装はコアに持たず、`ene-plugin-abi` のプロバイダー提供仕様を実装するプラグインとして分離します。

- `ene-plugin-providers`（標準組み込み・クラウド／互換 API プラグイン）は OpenAI（Responses / Chat Completions）、OpenAI 互換（Ollama・vLLM 等）、OpenRouter、Anthropic、Gemini、さくらの AI Engine、VOICEVOX 互換、Raw STT などの標準アダプターをテーブル駆動で提供します。読み上げ（OpenAI 互換）は `sentence`（文単位 `POST /audio/speech`）と `stream`（WebSocket `/audio/speech/stream`）を設定で切替可能です。
- `apps/ene-plugin-local-runtime`（同梱 sidecar プラグイン・ローカル推論ランタイム）は `ene-host` 本体に静的結合せず、同梱の外部常駐 RPC（sidecar）プラグイン（ID: `ene.local-runtime`）として独立実行します。llama.cpp・whisper.cpp・speech.cpp・VOICEVOX の検証付きダウンロード（および任意カスタム GGUF の登録）、GPU 検出、資源予算管理、子プロセス起動を sidecar 側へ隔離し、`stdio` JSON-RPC 制御と `127.0.0.1` ローカル HTTP ストリーミングの分離によって詰まりなく Host と接続します（[ローカル推論ランタイムの設計](local-models.md)）。クラウド API のみの VPS 環境では有効化・配置しないことでホストを最小構成に保て、カーネルからは他の接続とまったく同じ 1 つのプロバイダー接続（`ene-local`）として見えます。
- サードパーティ独自プロバイダーでは、外部常駐 RPC プラグインが `providers` 能力（必要なら `model_lifecycle` 能力）を宣言することで任意の独自 API や推論バックエンドを追加できます。

---

## 3. 設定の 3 層構造（`SettingField` 単一宣言）

接続・モデル使い方・声の設定はすべて同じ `SettingField` 宣言から UI 描画・保存時バリデーション・既定値解決を行います。Host プラグインの設定も同じ型を使います。

| `type` | 値 | 型ごとの項目 |
| --- | --- | --- |
| `text` | 文字列 | — |
| `number` | 数値 | — |
| `boolean` | 真偽値（スイッチ） | — |
| `choice` | `choices` のどれか 1 つの `value` | `choices: [{ "value", "label", "description"? }]` |
| `secret` | キーチェーンに隔離する文字列 | — |
| `object` | 決まった項目の組 | `fields: [SettingField]` |
| `list` | 同じ形の行の並び | `item_fields: [SettingField]` |

| 層 | 問い | 宣言元 | 保存先 |
| --- | --- | --- | --- |
| **接続** | どこへどう繋ぐか | プロバイダープラグイン | `Connection.settings`（秘密鍵はキーチェーン隔離） |
| **使い方** | このモデル・枠をどう呼ぶか（文脈長、推論レベル、画像入力等） | モダリティ＋モデル既知情報 | `ModelAssignment.settings` |
| **声** | どう喋るか（話者、速度、`speech_guide`、`speech_markup`） | TTS プロバイダー | `Companion.voices[].settings` |

- `POST /v1/providers/describe-model` はエンジンを起動せずに使い方・声の `SettingField` を返します。エンジン起動が要るのは話者一覧（`POST /v1/providers/voices`）のみです。
- 声の設定はキャラクターパッケージとして他ホストへ移動するため保存時に未知キーを拒否せず、エンジンが知る項目だけを読み取ります。
- 声の書き方（`SpeechGuide`）：`speech_guide` と `speech_markup` により TTS 固有の声タグ（`[laughs]`・`<happy>` 等）を指示・表示除去します。Body のインライン表現タグ（`[[expr:...]]`）とは構文が衝突しません。

---

## 4. モデル能力（文脈長・出力上限・画像対応）の決定順

1. 利用者が割り当てに明示した値（`ModelAssignment.settings.context_length` 等。ローカル推論では `llama-server -c` にもそのまま反映される）
2. 接続先サーバーの自己申告（OpenAI 互換のモデル一覧、llama.cpp `/props`、Ollama `/api/show` 等。接続ごとにキャッシュ）
3. カタログ定義（ローカルカタログ / models.dev 等）
4. 既定値（文脈長 **32,768** トークン）

出力上限は `min(モデル出力上限, 4,096, 文脈長 / 4)` とし、残りをプロンプト予算に充てることで文脈超過を防ぎます。

---

## 5. 対話エンジン（音声対話の差し替え点）

4 つのモダリティは「1 回呼んで 1 つ返る」部品です。その上に、聞く・考える・話すをつなぐ**対話エンジン**を 1 段置き、音声対話の進め方をここで差し替えられるようにします。

| 対話エンジン | つなぎ方 | 段階 |
| --- | --- | --- |
| `cascade` | `Stt` → `Language` → `Tts`。ターン制と任意の `QuickReply` | 標準。最初に作る |
| `duplex` | [Shizuku-Duplex](../references.md#shizuku-duplex) のように音声を直接やり取りする全二重モデル。相槌・割り込み・間はモデルが決め、ツール実行や深い思考は裏の `Language` に任せる | 将来。枠だけを空けておく |

- 受け取るもの：マイク音声または確定した文字、組み立て済みのプロンプト、使えるツール。
- 返すもの：表示用の本文、音声、`Expression`、ツール呼び出し、発話の区切り、利用者の発言の転写。
- どのエンジンでも、会話ログ・記憶・承認・作業への委譲は同じ道を通ります。全二重でも、利用者の発言は転写を `user.text` として記録し、確認への返事の根拠に使えます。
- 割り込みで止めるかどうかは、`cascade` では Host が（[クライアント設計](client.md#4-2-読み上げと割り込み判定)）、`duplex` ではモデルが決めます。Voice WS は音声を双方向に流し続けられるため、通信の形は変えません。
