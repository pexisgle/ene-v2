# プラグイン拡張の設計（`ene-plugin-abi`）

> **ステータス: 目標とする設計（一部だけ実装済み）**　ここに書くのは ene の理想の姿で、クレート名・API・画面は現行のコードにまだ存在しないものを含みます。現在の動作はソースコードとテストを確かめてください。

この文書では ene の拡張アーキテクチャと Host プラグイン仕様（`ene-plugin-abi`）を定めます。
全体構成は [全体アーキテクチャ](../architecture.md)、通信仕様は [ホスト API](../api.md)、セキュリティ境界の背景は [作業実行の設計](work.md) を参照してください。

---

## 1. 基本方針：プラグイン基盤は Host に 1 つだけ（完全差し替え可能な境界）

ene ではプラグイン基盤の入れ子（マトリョーシカ構造）を作らないことを原則とします。

| 対象 | 拡張の考え方 |
| --- | --- |
| Host（`ene-host`） | 唯一の統一プラグイン基盤（`ene-plugin-abi`）を持つ。承認・記憶/心/成長・見守り選別・作業戦略・クラウドプロバイダー・ローカル推論（同梱 sidecar）・スケジュール・MCP ブリッジ・ホスト側ワークスペースなど、標準機能もサードパーティ拡張もまったく同じ仕様で動き、公式バイナリのまま標準プラグインをサードパーティ製へ差し替えられる。 |
| Node（プロトコルロール） | プラグイン基盤を持たない。`Node` は純粋な通信仕様（型定義とメソッド）であり、端末アプリ（公式デスクトップ等）が複数のローカル `Node` 機能（ワークスペース・画面操作子プロセス等）を束ねて申告することも、別機器の単体 `Node` を追加接続することもできる。 |
| Presence（各 Client 実装） | 各 Client 実装の自由（Host は一切関知しない）。公式デスクトップ（`apps/ene-desktop`）は、演出と観測の解釈を足せる[端末のプラグイン](client.md#5-3-端末のプラグイン演出と観測の解釈)を持つが、デスクトップアプリ内部に閉じる。 |

### 特定プラグイン専用 API を持たないクリーンなコア境界
コア（`ene-host-kernel`）は「連続タイムライン（`messages` + `companion_timeline`、FTS5 全文検索 `session_search` 付き）・バックグラウンド要約スナップショット・不変 `Profile`・並列 `WorkSession`・統一 `Stimulus`/Attention・薄い安全不変条件・基本 4 モダリティ呼び出し（優先度付き）」だけを単一所有します。
記憶や承認といった特定プラグイン専用の HTTP エンドポイントや非公開経路（旧 `memory_store` / `approval_store` / `summary_writer`）はコアに設けません。代わりにすべての Host プラグインが汎用プラグイン HTTP API 3 本（設定 `PUT /v1/plugins/{id}`、データ初期化 `DELETE /v1/plugins/{id}/data`、固有リソース参照・操作パススルー `POST /v1/plugins/{id}/action`）と標準フック・コアコールバック（並列 `on_compact`・`before_turn`・観測文脈付き `before_tool` 等）を対等に使えるようにすることで、設定・管理画面からの確認・編集と外部プロセス製プラグインへの差し替えを両立します。

---

## 2. Host プラグインが宣言・提供できる能力（`PluginDescriptor`）

すべての Host プラグイン（組み込み Rust・同梱/外部常駐 RPC・宣言型 MCP ラッパー）は、起動時に単一の `PluginDescriptor` を宣言します。ホストはこの宣言をメモリ上のレジストリに単一所有し、呼び出しごとのディスク走査は行いません。

```jsonc
{
  "abi": 1,                                     // この契約（ene-plugin-abi）の版
  "id": "ene.approval",                         // 英小文字・数字・ドット・ハイフン
  "name": "操作の確認と監査",
  "version": "1.0.0",
  "description": "高速静的ルール・Auto判断LLM・広い許可スコープ・監査ログでツール実行を見守ります。",
  "settings": [                                 // SettingField 配列（構造化リスト/テーブル含む UI 自動生成・検証の単一ソース）
    { "key": "mode", "label": "確認モード", "type": "choice", "choices": [{ "value": "auto", "label": "自動", "description": "大事な操作だけ確認します" }, ...], "default_value": "auto" },
    { "key": "policy_note", "label": "Auto判断ポリシー（自由文）", "type": "text", "default_value": "" },
    { "key": "rules", "label": "個別ルール一覧", "type": "list", "item_fields": [...] }
  ],
  "model_slots": [                              // 任意で使うモデル用途枠（fallback: "decision" で共通 Decision Model を経由）
    { "id": "approval.decision", "modality": "language", "fallback": "decision" }
  ],
  "capabilities": [],                           // オプショナル能力（例: model_lifecycle）
  "action_sets": { "audit.v1": ["audit.list"] }, // 対応する標準の操作名（3-6）
  "hooks": [
    { "event": "before_tool", "critical": true, "priority": 100, "timeout_ms": 15000 },
    { "event": "after_tool", "critical": false, "priority": 500, "timeout_ms": 3000 }
  ],
  "tools": [ ... ],                             // このプラグインが提供するツール定義（各ツールは exposure: "head_pinned"|"work"［省略時］、risk: "read_only"|"mutating"|"external"、command: bool を宣言）
  "providers": [ ... ],                         // このプラグインが提供するモデルプロバイダー種別
  "work_harnesses": [ ... ],                    // このプラグインが提供する作業戦略（WorkHarness）
  "stimulus_sources": false                     // 自発的に Stimulus を発行するか（送れるのは schedule.due と plugin.event だけ）
}
```

### 役割ごとの 3 つの契約

プラグインが実装する契約は、役割ごとに 3 つに分けます。1 つのプラグインが複数を実装してもかまいません。どれを実装するかは宣言（`hooks` / `tools`、`providers`、`work_harnesses`）から決まります。使わない契約のメソッドを「未対応」で埋める必要はありません。

| 契約 | 受け持つもの | 使えるコールバック（共通分に加えて） | 標準の例 |
| --- | --- | --- | --- |
| `Extension` | フック、ツール、アクション | 過去会話の検索、刺激の発行 | 承認、記憶、見守り、ホストツール |
| `ModelProvider` | 4 モダリティのモデル呼び出し、モデルと話者の一覧、設定項目の宣言、任意の導入・削除（`model_lifecycle`） | モデル割り当ての依頼（`model_lifecycle` のみ） | クラウドプロバイダー、ローカル推論 |
| `WorkHarness` | 1 回の `WorkRun` の進め方 | 受け持っている `WorkRun` のツール実行、報告、質問、状態の保存 | 標準の作業ループ、ACP ブリッジ |

- 共通：起動と終了、設定、専用ストレージ、宣言した `model_slots` でのモデル呼び出しは、どの契約でも使えます。
- フックは 1 つずつ専用の入出力を持つ型付きメソッドにします（例：`before_tool` は `BeforeToolVerdict` だけを返す）。違うフックの戻り値を返す誤りは、組み込みではコンパイル時に、常駐 RPC では受け取るときの検証で分かります。検証に落ちた応答は、そのフックの失敗として扱います。
- `ModelProvider` の入出力は [モデルとプロバイダーの設計](models.md#modelprovider-の契約) に定めます。

### オプショナル拡張能力（`capabilities`）

| 能力名 | 宣言する代表プラグイン | 内容（コアとの明示契約） |
| --- | --- | --- |
| `model_lifecycle` | `ene.local-runtime` | `POST /v1/providers/install`・`DELETE /v1/providers/install`・`DELETE /v1/providers/models` を受け持ち、カタログモデルの導入や任意ローカル GGUF の登録完了時に `model_assignments` 更新をコアへ依頼する。 |

設定の型は [`SettingField`](models.md#3-設定の-3-層構造settingfield-単一宣言)、ツールの `risk` の区分は [作業実行の設計](work.md#危険度の区分) に定めます。

### 契約の版と表示する文言

- 版：1.0 までは、版をまたぐ互換を約束しません。`abi` がホストの対応する版と合わないプラグインは読み込まず、設定画面に理由とホストの版を示します。設定・データ・有効の印はそのまま残すので、対応する版へ更新すれば元どおり使えます。承認プラグインのような `critical` フックを持つものが読み込めないときの扱いは [3-5](#3-5-有効な-critical-プラグインが落ちているときの扱い) と同じです。
- 文言：`name`・`description`・`label` など画面に出す文字は、1 つの文字列か、言語別の組（`{ "ja": "確認モード", "en": "Approval mode" }`）で書けます。文字列はどの言語でもそのまま出します。組に画面の言語がなければ、英語、日本語、残りのどれかの順で選びます（[画面の言語](client.md#5-4-画面の言語)）。

### 「頭」に固定するツール（`head_pinned`）の条件

ツールの公開先は 2 つです。`work`（省略時）は「手」だけに見え、`before_tool` の承認を通ります。`head_pinned` は「頭」に固定で見え、対話を待たせないよう `before_tool` を通しません。そのため `head_pinned` にできるのは、次のすべてを満たすツールだけです。

- 外部へ出ない：`"external_io": false` を宣言します。ネットワーク・`Node`・作業フォルダーには触れず、自分の保存領域とコアのコールバックだけを使います。`risk` が `external` のツールと `command: true` のツールは認めません。
- 短時間で返る：`timeout_ms`（目安 3 秒以下）を宣言します。過ぎたらエラーとして「頭」へ返し、会話を続けます。
- 利用者が認めている：導入時に、該当するツールの名前と説明を示して確かめます。認めないとき、および更新で新しく増えたときは、認められるまで `work` として扱います。同梱の標準プラグインは最初から認めた状態で始めます。

`after_tool` の監査は「頭」のツールにもかけます。外部プロセスのプラグインが宣言どおり外へ出ないかを、コアは確かめられません。導入時の確認画面でそのことも示します。

---

## 3. フック契約と安全不変条件

### 3-1. フック一覧と戻り値

| フック名 | 実行タイミング | 主な用途 | 許可される戻り値 |
| --- | --- | --- | --- |
| `on_stimulus` | 刺激が Attention 層へ届いた直後 | プライバシーマスク、重複・頻度制御、軽量選別（見守り） | `Continue` / `Mutate(payload_only)` / `Drop`（[捨ててよい種類](core-concepts.md#stimulus-の種類)だけ） |
| `before_turn` | 対話ターン（または `WorkSession`）のプロンプト構築時 | `Growth`・ユーザー前提メモ・`Mind`・想起 `Memory`・（「手」のみ）`Skill` / `context_memory`・`AmbientState` の注入 | `PromptContribution { static_prefix?, dynamic_tail? }` |
| `before_tool` | **「手（`WorkSession`）」のすべての外部ツール実行直前**（ホストプラグイン・MCP・Node 共通）。`FrozenCall` に加え読み取り専用の `ToolApprovalContext`（作業セッションの目的と発端 `origin`・直前ステップの観測テキスト／最新 `blob_ids`）を受け取る。「頭」の `head_pinned` ツールでは呼ばれない | 3段承認ゲート（静的ルール → Auto判断LLM → 回答者を指定した確認）、カスタム禁止ルール | `Allow` / `Ask(AskRequest)` / `Deny(reason)` |
| `after_tool` | ツール実行完了後（「頭」の `head_pinned` ツールを含む）、および拒否・取り消しで実行しなかったとき（結果に区別を付ける） | 監査ログ、メトリクス、観察 | なし（通知のみ） |
| `on_compact` | バックグラウンド会話圧縮の実行時（**コアの要約生成と並列に発火**）。対象メッセージ範囲 ID と、発言ごとの ID を付けた生ログ断片を受け取る | エピソード記憶・`Mind`・ユーザー前提メモの抽出整理、長期熟成 `Slow Reflection`（ID 範囲に基づく冪等更新） | `Ok` / `Err` |
| `on_action` | 設定・管理画面やクライアントから `POST /v1/plugins/{id}/action` が呼ばれたとき | プラグイン固有のリソース取得・編集（記憶・心・`SKILL.md` 一覧管理、監査ログ取得等） | 任意の JSON 応答 |
| `on_history_erased` | 履歴の全消去（`POST /v1/history/erase`）またはプラグインデータ初期化（`DELETE /v1/plugins/{id}/data`）のとき | プラグイン側ストレージからの物理消去。`scope` が `conversation`（履歴の全消去）なら会話由来のデータだけ、`all`（データ初期化）ならすべてを消す | `Ok` / `Err` |
| `on_companion_deleted` | コンパニオン削除時（または `?companion_id=` 付きデータ初期化時） | 該当コンパニオンの個別データの物理消去。全員で使う `Shared` の記憶と監査ログは残す | `Ok` / `Err` |

#### `on_stimulus` の決まり

- 受け取る種類を `kinds` に宣言します（例：`{ "event": "on_stimulus", "kinds": ["presence.observation", "node.event"], "critical": false }`）。宣言していない種類では呼ばないので、普段の返事は遅くなりません。
- 捨ててよくない種類に `Drop` を返したときは、`Continue` として扱い、警告を記録します。
- `Mutate` で書き換えた本文は、履歴・検索・モデルのすべてに使います。

### 3-2. コアが強制する安全不変条件

承認の方針自体はプラグイン（高速静的ルール＋Auto判断LLM）と「頭」の判断が担い、普段の利用者に承認を意識させません。その前提として、`ene-host-kernel` は次の 5 つの不変条件を強制します。`on_stimulus` は `priority` の小さい順（同値はプラグイン ID 昇順）に前の結果を引き継いで実行します。`before_tool` の結果は実行の順番によりません（OS サンドボックスは各ツール／Node 実装が備える補助機構です）。

1. 拒否権（Veto）：`before_tool` の戻り値は `Allow` / `Ask` / `Deny` のみで、コアは全フックの判定のうち最も厳しいものを採ります。1 つでも `Deny` があれば拒否が確定し、ほかのフックの許可や、利用者・「頭」の回答でも覆りません。
2. Fail-Closed 区分：利用者が有効にしているプラグインの `critical: true` フック（例：承認プラグイン）が応答できないときは処理を進めません（`before_tool` は `Deny`）。一方、見守り選別などの `critical: false`（`advisory`）フックは一時的な未起動やタイムアウト時も警告ログを出して続行します。詳細は [3-5](#3-5-有効な-critical-プラグインが落ちているときの扱い) に示します。
3. 実行引数の凍結と観測文脈の読み取り付与：フック鎖へ入る前に「対象（Node / プラグイン ID）・ツール名・正規化済み引数・実行スコープ」を `FrozenCall` として固定し、フック通過後に引数が差し替わらないことを保証します。あわせて `before_tool` には直前ステップの画面情報や作業の目的・発端（`ToolApprovalContext`）を読み取り専用で添え、1 往復のまま高精度な自動スクリーニングを可能にします。
4. プラグイン管理境界と `on_stimulus` 改ざん禁止：プラグイン自体の導入・有効化・設定変更・データ消去は `presence` ロールの HTTP API のみが受け付け、AI のツールとしては公開しません。また `on_stimulus` の `Mutate` は本文のマスク・要約・メタデータ付与のみを許し、`kind`（`user.text` への偽装等）・`source`・`urgency` の上位昇格は拒否します。確認への返事はフックを通す前の原文で受け取ります。
5. 回答者の区別：確認要求の `answerer` が `user` のものは、利用者本人のカード操作か、確認を出した後に届いた本人の発言（`user.text`）の ID がなければ通しません。`companion` のものは「頭」が会話文脈から代わりに答えられます。どちらにするかは確認を出すフックが決め、フックの間で分かれたときは `user` を採ります。

### 3-3. 判定のまとめ方と確認待ち

コアは `before_tool` の判定を、`Allow` ＜ `Ask`（`companion`）＜ `Ask`（`user`）＜ `Deny` の順に厳しいものとして 1 つにまとめます。確認カード・保存・再開はコアが受け持ち、フックは判定だけを返します。

| まとめた判定 | コアの動き |
| --- | --- |
| `Allow` | そのまま実行する |
| `Ask` | 確認を出し、回答を待つ |
| `Deny` | 実行せず、理由を「手」へ返す |

- `Ask` には、尋ねる理由、答えるべき人（`answerer` が `companion` か `user`）、まとめて許可できる範囲（あれば）を付けます。複数のフックが `Ask` を返したら、理由を並べて 1 回だけ尋ねます。
- 許可の回答を受けたら、コアは実行の直前に、同じ `FrozenCall` でもう一度全フックを呼びます。このとき `ToolApprovalContext` に、誰がどの選択肢で答えたかを添えます。選択肢はそれを出したフックにだけ伝え、ほかのフックには「誰が答えたか」だけを伝えます。
  - フックはここで、一時許可や「次回から常に許可」を自分のストレージへ保存します。回答を受け取るための専用メソッドはありません。
  - 答えた人の範囲に収まる `Ask` は、回答済みとして扱います。`companion` の回答の後で `user` の `Ask` が出たときだけ、本人へ尋ね直します。
  - `Deny` と、落ちている `critical` フックは、ここでも実行を止めます。待っている間に設定が変わっても、再起動をまたいでも、不変条件 1 と 2 が保たれます。
- 断られたとき、または元の作業が終わったときは実行せず、`after_tool` で知らせます。

#### 標準の 3 段承認との対応


1. `before_tool` フック（標準は `ene-plugin-approval`）が、①高速静的ルール と ②Auto判断LLM（`approval.decision` → ホスト共通 `decision` → ホスト既定 `Language`、`policy_note` と `ToolApprovalContext` を参照）で即通過できない操作についてのみ `Ask` を返します。カーネルは `FrozenCall` と `WorkHarness` のチェックポイント状態と共に DB へ保存します。
2. `companion` は Auto判断LLM が「確認が必要だが、会話文脈で既に指示・同意されている可能性がある」と判定したケースです。カーネルは会話文脈を持つ「頭」に別呼び出しで確認を求め、直近の会話ですでに利用者が同意していれば「頭」が `answer_interaction` で裏側承認して続行させます（「頭」へ判断が回る回数自体を最小化します）。同意が見当たらないか迷うときは `user` に切り替えます。判定モデルが答えなかった操作のうち、危険度が `external` でないものもここへ回します。
3. `user` はメール送信・SNS 投稿・決済・重要削除など、必ず利用者本人の意思確認を要する操作に使います。`approval_ui: true` の Presence へ `interaction.open` カードを出しつつ、コンパニオン自身の言葉で尋ねます（Node には `state.guard` `{ "interaction_pending": true }` のみを通知します）。利用者はカードを押すか、声・文字で自由に答えます。「頭」は返答の意味を読み取り、根拠にした発言の ID を添えて `answer_interaction` を呼びます。
4. カーネルが回答者を確かめ、回答を添えて `before_tool` をもう一度通します。承認プラグインはここで、広いスコープ（フォルダー単位・コマンドプレフィックス単位・アプリ単位・MCP サーバー単位）の一時許可またはルールを保存し、判定モデルを呼ばずに `Allow` を返します。カーネルは `FrozenCall` を実行し、`WorkSession` を続けます。

### 3-4. `before_turn` の構造化 2 スロット（プロンプトキャッシュ保護）

`before_turn` フックは会話履歴やユーザー入力を直接書き換えられません。以下の 2 スロットへの追記のみを許可し、プラグイン ID 昇順で決定的に結合することで LLM のプレフィックスキャッシュを維持します。
- `static_prefix`：端末切り替えをまたいでキャッシュされる静的先頭です（`Profile` の直後に配置。例：`Growth`・ユーザー前提メモ）。途中で変わっても、先頭は次の会話圧縮まで書き換えず、新しい本文を次のターンの末尾に 1 回載せます。
- `dynamic_tail`：ターンごとに変わる動的末尾です。送った内容はターンの記録に残し、次のターンからは履歴の一部として同じ文のまま送ります。前に送ったものと同じ本文は、コアが省きます（会話履歴の後ろに配置。Presence の `body` カタログ・`SpeechGuide` に加え、`Mind`、想起 `Memory`、「手」専用の `Skill` 一覧・`context_memory`、`AmbientState`、滞留通知など）。

### 3-5. 有効な critical プラグインが落ちているときの扱い

「利用者がオンにしているか（設定）」と「いま動いているか（状態）」は別々に記録します。コアは最後に確認した `critical` フックの宣言を DB に保存し、プラグインを読み込めないときも、何を止めるべきかを判断できるようにします。

| 設定 | 状態 | ツール実行 |
| --- | --- | --- |
| オフ、または未導入 | — | そのフックなしで進める。**承認プラグインをオフにすると、確認なしで実行する** |
| オン | 正常 | フックの判断に従う |
| オン | 正常だが、フックの中で使う判定モデルが答えない（時間切れ・接続エラー・未起動） | フックが `Ask` を返し、`companion` か `user` の確認へ回す（[作業実行の設計](work.md#3-2-標準承認プラグインene-plugin-approvalの-3-段-auto-first-仕様)） |
| オン | 起動中・クラッシュ・フック自体のタイムアウト・読み込み失敗・再起動の中止 | **実行しない** |

- フックの中でモデルを呼ぶプラグインは、モデルの待ち時間をフックの `timeout_ms` より短く切り、答えがないときの戻り値を自分で決めます。モデルの混雑を、プラグインの故障として扱わせないためです。
- オフにできるのは利用者だけです。コアが故障を理由に設定をオフへ変えることはありません。
- 承認プラグインをオフにするときは、「以後すべての操作を確認なしで実行する」ことを示し、確かめてから反映します。
- 障害中も会話は続けられます。コンパニオンと設定画面は障害を伝え、再起動するかオフにするかを利用者に選んでもらいます。

### 3-6. 設定画面のための標準の操作名（`action_sets`）

`POST /v1/plugins/{id}/action` の中身はプラグインが自由に決められます。ただし、設定画面に決まったページを持つ次の 4 種類は、操作名と入出力の形を `ene-plugin-abi` で定めます。記憶や承認を他社製に差し替えても、同じページがそのまま動くようにするためです。

| 種類 | 扱うもの | 操作名 |
| --- | --- | --- |
| `memory.v1` | エピソード記憶・前提メモ・`Growth`（`kind` で分ける）と `Mind` | `memory.list`（検索と続きの取得を含む）・`memory.update`・`memory.delete`・`mind.get`・`mind.update` |
| `skill.v1` | `SKILL.md` | `skill.list`・`skill.get`・`skill.save`・`skill.delete` |
| `schedule.v1` | 予定 | `schedule.list`・`schedule.save`・`schedule.delete` |
| `audit.v1` | 監査ログ | `audit.list` |

- プラグインは `action_sets` に、対応する種類と操作名を書きます。一部だけでもかまいません。たとえば `memory.delete` がなければ、画面は一覧だけを出して削除のボタンを出しません。
- 設定画面は、プラグインの ID ではなくこの宣言を見てページを描きます。同じ種類を複数のプラグインが宣言していれば、プラグインごとに分けて並べます。
- 宣言のないプラグインでは、空の一覧を出さずに「このプラグインは一覧に対応していません」と示し、設定欄だけを出します。
- 画面はすべて ene が描きます。プラグインが HTML を渡して独自の画面を出す方法は用意しません。表と操作の形をプラグインが宣言する汎用のページは、必要になったら同じ契約へ足します。

---

## 4. プラグイン専用ストレージ・秘密情報・確実な物理消去

コアの `ene.sqlite` にプラグインごとのテーブルを混ぜず、次の 2 層を提供します。

どちらの層でも、保存するデータを「会話由来」（`conversation`）と「設定」（`settings`）に分けます。履歴の全消去で消えるのは会話由来だけです。

| 区分 | 当たるもの | KV での付け方 | 専用データディレクトリでの置き場所 |
| --- | --- | --- | --- |
| `conversation` | 記憶、心、`Growth`、ユーザー前提メモ、`context_memory`、コンパニオンが作業で覚えた `SKILL.md` | `data_class` を省略 | `settings/` 以外のすべて |
| `settings` | 予定、承認ルール、監査ログ、利用者が自分で追加した `SKILL.md` | `data_class: "settings"` を付けて保存 | `settings/` の下 |

付け忘れたデータは会話由来として消えます。消したはずの会話が残るより、消えすぎる方を選びます。

1. Host 管理 KV API（`storage.get / set / delete / list`）：プラグイン ID で隔離されたキー・バリュー領域です。保存時に `data_class` を付けられます。予定・承認ルール・小さな状態など大半のプラグインはこれだけで完結します。
2. 専用データディレクトリ（`<state>/plugins-data/<plugin_id>/`）：記憶プラグイン（FTS5 + Vector 用の独立 `memory.sqlite`）やローカル推論 sidecar プラグイン（エンジン・モデルの保存先）など高度な索引やファイル管理が必要なプラグイン向けです。SQLite を使う場合は、プラグイン自身が WAL・`secure_delete` を設定し、消去時に `wal_checkpoint(TRUNCATE)` まで行います（`ene-store` には依存しません）。
3. 秘密情報（`type: "secret"`）：`SettingField` で `secret` と宣言された項目はホストのキーチェーンへ隔離保存され、設定一覧 API には「設定済みかどうか」しか返しません。外部プラグインへは起動時の `env` のみで渡し、コマンドライン引数への展開は禁止します。
4. 物理消去の確実性（`DELETE /v1/plugins/{id}/data` / `on_history_erased` / `on_companion_deleted`）は次のとおり扱います。
   - 設定画面から特定プラグインのデータ初期化（`DELETE /v1/plugins/{id}/data`）または履歴全消去（`POST /v1/history/erase`）を実行でき、無効中のプラグインについてもコアが KV 領域と専用データディレクトリ（`<state>/plugins-data/<plugin_id>/`）を直接削除できます。履歴全消去では会話由来の分だけを消すので、予定のプラグインを一時的にオフにしていても予定は残ります。データ初期化では両方を消します。
   - 稼働中のプラグインが `Err` またはタイムアウトを返した場合、コアは成功へ丸め込まず、未完了のプラグイン ID をエラー詳細（`ErrorReason::PartialEraseFailed`）で明示返却し、再試行を促します。コンパニオン削除時に無効中のプラグインがある場合は、丸ごと削除するか次回起動時に消すかを選べます。
   - 会話データを持たないプラグイン（ローカル推論など）はマニフェストで `stores_conversation_data: false` を宣言し、履歴全消去の対象から外れます。プラグイン自体をアンインストールするときは専用データディレクトリも削除します。

---

## 5. 実行アダプター（組み込み Rust ＋ 同梱/外部常駐 RPC ＋ 宣言型 MCP ラッパー ＋ 将来 WASM 余地）

`ene-plugin-abi` の内部契約を 1 つに固定したうえで、用途に応じた実行アダプターを提供します。

### 5-1. 組み込み Rust プラグイン（標準同梱）
標準のコア周辺機能はそれぞれ独立した Rust クレートとして、[3 つの契約](#役割ごとの-3-つの契約)のうち必要な trait を実装し、`apps/ene-host` で配線します。ワークスペース内で依存してよいのは `ene-plugin-abi` と、汎用インフラ部品の `ene-workspace` / `ene-sidecar` だけです。カーネル内部へ依存できないため、標準機能だけの近道は作れません。

| 標準プラグインクレート | 主な役割 |
| --- | --- |
| `ene-plugin-approval` | Auto-First の `critical` `before_tool` 承認ゲート（おまかせ自動・慎重・全承認、Decision Model `approval.decision` による Auto 安全確認と MCP ツール自動 3 分類、広い許可スコープ、サーバー別プリセット、プラグイン `SettingField` ルール設定）＋ `after_tool` 監査ログ |
| `ene-plugin-memory` | 3 層人格の `Growth` / `Mind`、2 枠のユーザー前提メモ、エピソード `Memory`（FTS5 + Vector）、Hermes 型 `SKILL.md` と `context_memory`、並列 `on_compact` 整理・長期熟成 `Slow Reflection`、`memory` / `skill_manage` / `context_memory` ツール |
| `ene-plugin-perception` | `presence.observation`（画面・ウィンドウ見守り）・`node.event`（センサー・外部通知）・時間経過（ハートビート／アイドル）等の能動 `Stimulus` を対象とする `advisory`（`critical: false`）の `on_stimulus` 見守り・イベント選別（プライバシーマスク・重複/頻度制御・Decision Model `attention.triage` による軽量トリアージ、選別モデル未稼働時はクールダウンのみで通過可。`local_only` の観測は要約だけを通す） |
| `ene-plugin-work` | 標準ツール実行ループ（Work 戦略）、複雑作業時の `skill_nudge`、作業の重さ別モデル枠（`work.light` / `work.standard` / `work.deep`）。外部 ACP ブリッジも同契約のプラグインとして提供可（[5-6](#5-6-作業戦略workharnessの契約)） |
| `ene-plugin-providers` | クラウド・互換 API プロバイダー（OpenAI / OpenAI 互換 / OpenRouter / Anthropic / Gemini / さくらの AI Engine / VOICEVOX 互換 / Raw STT 等） |
| `ene-plugin-host-tools` | 単発/定期スケジュール（`Stimulus(Queue)` 発行、任意の `ttl` 対応）、ホスト側作業フォルダー（`ene-workspace` ＋ 軽量サンドボックス）、外部 MCP サーバーブリッジ（宣言型 MCP ラッパーの実行基盤も兼ねる） |

### 5-2. 同梱／外部の常駐 RPC プラグイン（制御 `stdio` JSON-RPC ＋ データ転送の分離）
ローカル推論ランタイム（`apps/ene-plugin-local-runtime`）およびサードパーティの高機能 Host プラグインは、常駐 sidecar プロセスとして起動し、`stdin` / `stdout` 上で双方向の JSON-RPC 2.0（1 行 1 JSON の NDJSON）を話します（`stderr` は構造化ログ専用）。従来の「イベントごとの OS プロセス起動」は廃止します。

- 双方向 JSON-RPC 契約（制御プレーン）では次のメソッドを使います。
  - 共通
    - Host → Plugin：`plugin/initialize`, `plugin/shutdown`。
    - Plugin → Host：`host/storage.{get,set,delete,list}`, `host/model.call`（宣言済み `model_slots` 経由の推論依頼。[共通の型](models.md#7-1-呼び出しと応答)でやり取りする。`priority: "interactive"|"work"|"background"` 埋め込み時の `purpose: "query"|"document"`、ローカルの接続だけを使う `local_only` を指定可）。
  - `Extension`
    - Host → Plugin：`hook/<フック名>`（フックごとに入出力の形が決まる）, `tool/call`, `action/invoke`。
    - Plugin → Host：`host/history.search`（該当キャラの `companion_timeline` 上の読み取り専用過去会話検索）, `host/stimulus.emit`（`stimulus_sources: true` のみ）。
  - `ModelProvider`
    - Host → Plugin：`provider/open`, `provider/lifecycle`（`model_lifecycle` 能力のみ）。
    - Plugin → Host：`host/model_assignments.apply`（`model_lifecycle` 能力のみ）。
  - `WorkHarness`
    - Host → Plugin：`work/{start,input,cancel}`。
    - Plugin → Host：`host/tool.{search,load,call}`, `host/work.{report,ask,save_state,finish}`（実行中の作業を受け持つ間のみ）。
- 制御とデータプレーンの分離（パイプ詰まり防止）のため、LLM トークンストリーム・24 kHz TTS 音声・16 kHz STT 音声・画像埋め込みなどの連続データを単一の `stdio` NDJSON パイプへ詰め込む Head-of-Line Blocking や Base64 変換負荷を避け、`ene-plugin-local-runtime` 等のプロバイダープラグインは `provider/open` で `http://127.0.0.1:<port>`（一時 API キー付きのローカル HTTP エンドポイント）を返し、実データのストリーミングはホストからローカル HTTP へ直接接続します（軽量テキストのみの独自外部プロバイダー向けに `stream/chunk` 通知も利用可能とします）。

### 5-3. 宣言型 MCP ラッパー形式（`mcp_servers` ＋ `settings`）
ツール提供だけをコードレスでパッケージ化したい場合（同梱の `host-plugins/web-search` や既存 MCP サーバーの配布等）は、`plugin.json` に `entry` の代わりに `mcp_servers` と `settings` を書く宣言型 MCP ラッパー形式をサポートします。ホストは `ene-plugin-host-tools` の MCP ブリッジ経由で同一のツールパイプライン・設定画面・秘密情報隔離へ統合します。

- 配置と導入：`<state>/plugins/<id>/plugin.json`（同梱は `<exe>/host-plugins/<id>/`）に配置し、`presence` ロールの管理 API（`POST /v1/plugins/install`）からリモート経由を含め zip で取り込み可能です（パストラバーサル・シンボリックリンク・サイズ上限を検証）。最初から同梱されているオプションプラグイン（Web 検索等）は初期値オフですが、利用者が能動的に追加導入したプラグインはその場で有効化されます。
- ネイティブ常駐 RPC のマニフェスト例（`plugin.json`）は次のとおりです。
  ```jsonc
  {
    "id": "ene.local-runtime",
    "name": "ローカル推論ランタイム",
    "version": "1.0.0",
    "stores_conversation_data": false,
    "entry": {
      "command": ["./ene-plugin-local-runtime"], // OS 別の場合は { "windows": [...], "linux": [...], "macos": [...] }
      "env": {}                                 // secret は env のみに展開（コマンドライン引数へは禁止）
    }
  }
  ```
- 宣言型 MCP ラッパーのマニフェスト例（`host-plugins/web-search/plugin.json` 互換）は次のとおりです。
  ```jsonc
  {
    "id": "web-search",
    "name": "Web 検索",
    "version": "1.0.0",
    "settings": [
      {
        "key": "provider", "label": "検索サービス", "type": "choice", "default_value": "mwmbl", "required": true,
        "choices": [
          { "value": "mwmbl", "label": "mwmbl" },
          { "value": "searxng", "label": "SearXNG" },
          { "value": "brave", "label": "Brave" },
          { "value": "tavily", "label": "Tavily" },
          { "value": "exa", "label": "Exa" }
        ]
      },
      { "key": "endpoint", "label": "接続先 URL", "type": "text" },
      { "key": "api_key", "label": "API キー", "type": "secret" }
    ],
    "mcp_servers": {
      "search": {
        "command": ["./ene-web-search"],
        "env": {
          "ENE_WEB_SEARCH_PROVIDER": "${setting.provider}",
          "ENE_WEB_SEARCH_ENDPOINT": "${setting.endpoint}",
          "ENE_WEB_SEARCH_API_KEY": "${secret.api_key}"
        }
      }
    }
  }
  ```

### 5-4. ライフサイクルとサーキットブレーカー
- **ライフサイクル**：有効化時に Host がプロセスグループ / Job Object 内で起動し、`plugin/initialize` で `PluginDescriptor` と設定を受け取ります。設定変更・無効化・削除時は `plugin/shutdown` を送って終了を待ち、タイムアウト時はプロセスツリーごと回収します（アップデートや設定変更で既存の承認ルールを自動剥奪することはしません）。
- **クラッシュとサーキットブレーカー**：プロセスが予期せず終了した場合、実行中だった呼び出しは「成否不明」として終了（自動再実行しない）し、`critical` フックは即座に Fail-Closed（拒否）として機能します。再起動は指数バックオフ（1 秒・2 秒・4 秒…）で行い、**一定回数（例：5 分以内に 5 回）連続失敗した場合はサーキットブレーカーが発動して再起動を中止**し、「障害中」として理由を状態同期でクライアントへ通知します。設定は有効のまま変えないため、`critical` フックの対象は実行されません（[3-5](#3-5-有効な-critical-プラグインが落ちているときの扱い)）。

### 5-5. 将来の WASM アダプター余地
`ene-plugin-abi` のメッセージ型はすべてシリアライズ可能なスキーマ駆動データ型として定義するため、将来ポータブル配布や強いサンドボックスが求められた際は、カーネルや既存プラグインを一切変更せずに **WASM Component Model（WASI 0.3 / WIT）アダプター**を 1 クレート追加して同じ契約へ接続できます。

### 5-6. 作業戦略（`WorkHarness`）の契約
「手」の進め方は `work_harnesses` を宣言したプラグインが受け持ちます。標準の `ene-plugin-work` も外部の常駐 RPC プラグインも、使えるメソッドは次のものだけです。

| 向き | メソッド | 内容 |
| --- | --- | --- |
| Host → Plugin | `work/start` | 1 回の `WorkRun` を始める。`run_id`・指示・使えるツール・モデル枠・`before_turn` が添えた手順書一覧と環境メモ・前回保存した継続状態を渡す |
| Host → Plugin | `work/input` / `work/cancel` | 実行中の追加指示／中断 |
| Plugin → Host | `host/tool.call` | ツールを実行する。Host プラグイン・MCP・`Node` のどれでも、フックと承認を通る |
| Plugin → Host | `host/tool.search` / `host/tool.load` | 段階的開示で、必要なツールを探して読み込む |
| Plugin → Host | `host/work.report` / `host/work.ask` | 途中経過を伝える／利用者へ質問する。どちらも「頭」がコンパニオンの言葉で伝える |
| Plugin → Host | `host/work.save_state` | 次の `WorkRun` や再起動の後へ引き継ぐ状態を保存する（`host/tool.call` が確認待ちに入った際は、同一ステップ内の確定済み並列 `tool_calls` 結果を含むチェックポイント保存を必須とする） |
| Plugin → Host | `host/work.finish` | 結果を返して `WorkRun` を終える |

- モデルは `host/model.call` で使います。API キーはプラグインへ渡しません。応答で受け取った部品は、推論と `provider_data` も含めて、そのまま次の呼び出しへ渡します（[推論の持ち回り](models.md#7-2-推論の持ち回り)）。
- 呼び出しはすべて `run_id` に結び付けます。受け持っていない、または終わった `WorkRun` からの呼び出しは断ります。
- **外部の ACP エージェント**は、ACP ブリッジがこの契約へ読み替えます。ene のツールは 1 つの MCP サーバーとして `session/new` で渡し、エージェントからの `session/request_permission` は `before_tool` へ回します。どの ACP エージェントもそのまま動きます。ただし、エージェントが自前のツールを許可を求めずに使った分は、ene の承認にも監査にも現れません。接続の設定画面でそのことを示します。

### 5-7. 外部サービスへのログイン（リモート MCP の OAuth）

メール・予定・メモなどの外部サービスは、サービスごとの専用プラグインを作らず、OAuth に対応したリモート MCP サーバーとしてつなぎます。ログインは `ene-plugin-host-tools` の MCP ブリッジが受け持ちます。コアに専用の経路は足しません。

OAuth では、つなぐアプリが先に相手へ登録されている必要があります。[MCP の規格](https://modelcontextprotocol.io/specification/latest/basic/authorization/client-registration)が定める方法のうち、相手が対応するものを上から順に使います。

| 相手の対応 | ene のやり方 | 利用者から見ると |
| --- | --- | --- |
| 公開 URL での名乗り（CIMD） | ene の説明を GitHub Pages に置き、その URL を名乗る | ログインするだけ |
| その場での自動登録（DCR）だけ | つなぐときに自動で登録する | ログインするだけ |
| どちらもない（Google・GitHub・Slack・Asana など） | 利用者が相手のサービスで作ったクライアント ID を入れる。Google は [Personal mode](https://support.google.com/cloud/answer/13464323) で作る手順を画面に示す | 初回だけ登録が要る |

ログインは次の順に進めます。ホストが VPS にあっても同じです。

1. ブラウザーを開ける端末（公式デスクトップ）が、自分のループバックの空きポートで戻りを待ち、その戻り先を添えて `POST /v1/plugins/ene.host-tools/action` の `mcp.login_start` を呼びます。
2. ホストは PKCE の秘密値と `state` を作って手元に残し、開く URL を返します。端末はそれをブラウザーで開きます。
3. ログインが終わると、端末はブラウザーが戻ってきた URL を `mcp.login_finish` でホストへ渡します。
4. ホストは `state` を確かめ、トークンに交換してキーチェーンへ保存します。更新もホストが行います。トークンは端末にも、「頭」や「手」にも渡しません。

- 送信の前に相手のサーバーも確認を求めてくるとき（Gmail など）は、ene の確認と 1 枚のカードにまとめ、二重に尋ねません。
- 動作を確かめた接続先の一覧を設定画面に出します。一覧にないサーバーもつなげます。
- ene が代表して Google などへ登録するのは、利用者が増えてから考えます。
