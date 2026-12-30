# プラグイン拡張の設計（`ene-plugin-abi`）

> **ステータス: 目標とする設計（一部だけ実装済み）**　ここに書くのは ene の理想の姿で、クレート名・API・画面は現行のコードにまだ存在しないものを含みます。現在の動作はソースコードとテストを確かめてください。

この文書では ene の拡張アーキテクチャと Host プラグイン仕様（`ene-plugin-abi`）を定めます。
全体構成は [全体アーキテクチャ](../architecture.md)、通信仕様は [ホスト API](../api.md)、セキュリティ境界の背景は [作業実行の設計](work.md) を参照してください。

---

## 1. 基本方針：プラグイン基盤は Host に 1 つだけ（完全差し替え可能な境界）

ene ではプラグイン基盤の入れ子（マトリョーシカ構造）を作らないことを原則とします。

| 対象 | 拡張の考え方 |
| --- | --- |
| Host（`ene-host`） | 唯一の統一プラグイン基盤（`ene-plugin-abi`）を持つ。標準機能群（承認・記憶/心/成長・見守り選別・作業戦略・クラウドプロバイダー・ローカル推論ランタイム・予定/ホストツール）は独立クレート（`plugins/builtin/ene-plugin-*`）の **In-Process Rust `HostPlugin`** として同一プロセス内で損失ゼロ連携・個別の On/Off 管理を行い、利用者が再コンパイルなしで実行時に追加する拡張は **標準規格ベースの `plugin.json` パッケージ（MCP・ACP・単発 1 往復 Hook・`SKILL.md`）** で提供する。 |
| Node（プロトコルロール） | プラグイン基盤を持たない。`Node` は MCP（`rmcp`）互換の純粋な通信仕様（型定義とメソッド）であり、端末アプリ（公式デスクトップ等）が複数のローカル `Node` 機能（ワークスペース・画面操作子プロセス・ローカル MCP サーバー等）を束ねて申告することも、別機器の単体 `Node` を追加接続することもできる。 |
| Presence（各 Client 実装） | 各 Client 実装の自由（Host は一切関知しない）。公式デスクトップ（`apps/ene-desktop`）は、演出と観測の解釈を足せる[端末のプラグイン](client.md#5-3-端末のプラグイン演出と観測の解釈)を持つが、デスクトップアプリ内部に閉じる。 |

### 犠牲のないクリーンなコア境界（In-Process `HostPlugin` ＋ 標準外部パッケージ）
コア（`ene-host-kernel`）は「連続タイムライン（`messages` + `companion_timeline`、日本語 FTS5 全文検索 `session_search` 付き）・バックグラウンド要約スナップショット・不変 `Profile`・並列 `WorkSession`・統一 `Stimulus`/Attention・薄い安全不変条件・基本 4 モダリティ呼び出し（`rig-core` ネイティブ型・優先度付き）」だけを単一所有します。

一方で、すべての機能を無理に別プロセス（双方向 `stdio` JSON-RPC）相当のシリアライズ DTO 境界へ押し込めて DB 分断や型情報の欠落を招くことはしません。
- **組み込み機能（In-Process `HostPlugin`）**：同一プロセス内で `HostContext` を通じて、単一 `rusqlite` 上の **名前空間付き KV（`plugin_kv`）と日本語ハイブリッド検索索引（`plugin_index`）**、**`rig-core` ネイティブのメッセージ型（推論署名リプレイ対応）**、および **`BlobStore` 読み取りハンドル（画像参照）** を直接共有します。これにより 100% 原子的な履歴消去トランザクションとゼロコピー連携を保ったまま、機能ごとの綺麗な分離と On/Off 切り替えを実現します。
- **標準管理リソースの型付き OpenAPI 公開**：設定・管理画面で扱う標準リソース（記憶・心・スキル・予定・監査ログ）は、有効な `HostPlugin`（`action_sets` 対応）へディスパッチされる型付き OpenAPI ルート（`/v1/memories`・`/v1/mind`・`/v1/skills`・`/v1/schedules`・`/v1/audit`）として公開し、プラグイン無効時は明確に `409 plugin_disabled` を返します（プラグイン管理・データ初期化・OAuth 等の拡張アクションには `/v1/plugins/*` を使います）。
- **実行時の外部拡張（`plugin.json`）**：25 メソッドの手書き双方向 `stdio` JSON-RPC は設けず、利用者が追加する外部パッケージは業界標準の **MCP（`mcp_servers`）・ACP（`acp_agent`）・コールバック不要の単発 1 往復 Hook（`hooks`）・スキル手順書（`skills/`）** で構成します。

---

## 2. Host プラグインが宣言・提供できる能力（`PluginDescriptor`）

すべての Host プラグイン（組み込み Rust クレート・宣言的 `plugin.json` パッケージ）は、起動時に単一の `PluginDescriptor` を宣言します。ホストはこの宣言をメモリ上のレジストリに単一所有し、呼び出しごとのディスク走査は行いません。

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
- フックは 1 つずつ専用の入出力を持つ型付きメソッドにします（例：`before_tool` は `BeforeToolVerdict` だけを返す）。違うフックの戻り値を返す誤りは、組み込みではコンパイル時に、外部の単発 1 往復 Hook では受け取るときの検証で分かります。検証に落ちた応答は、そのフックの失敗として扱います。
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
- 利用者が認めている：導入時に、該当するツールの名前と説明を示して確かめます。認めないとき、および更新で新しく増えたときは、認められるまで `work` として扱います。同梱の標準プラグインは最初から認めた状態で始めます。利用者が後から外した許可は、再起動しても戻しません。

`after_tool` の監査は「頭」のツールにもかけます。外部コマンドを起動する `mcp_servers` や `hooks` のツールは外部 I/O を伴うため `head_pinned` にはできず、すべて `work` として扱います。

---

## 3. フック契約と安全不変条件

### 3-1. フック一覧と戻り値

| フック名 | 実行タイミング | 主な用途 | 許可される戻り値 |
| --- | --- | --- | --- |
| `on_stimulus` | 刺激が Attention 層へ届いた直後 | プライバシーマスク、重複・頻度制御、軽量選別（見守り） | `Continue` / `Mutate(payload_only)` / `Drop`（[捨ててよい種類](core-concepts.md#stimulus-の種類)だけ） |
| `before_turn` | 対話ターン（または `WorkSession`）のプロンプト構築時 | `Growth`・ユーザー前提メモ・`Mind`・想起 `Memory`・（「手」のみ）`Skill` / `context_memory`・`AmbientState` の注入。想起の手がかりには、利用者の言葉（`user_text`）か、それ以外のきっかけの本文（`stimulus_text`）を使う | `PromptContribution { static_prefix?, dynamic_tail? }`。失敗・時間切れのときは、直前の `static_prefix` を使い続けて先頭のキャッシュを保つ |
| `before_tool` | **「手（`WorkSession`）」のすべての外部ツール実行直前**（ホストプラグイン・MCP・Node 共通）。`FrozenCall` に加え読み取り専用の `ToolApprovalContext`（作業セッションの目的・発端 `origin`・ツールの宣言 `tool`・自由に使ってよい作業フォルダー `work_folders`・直前ステップの観測テキスト／最新 `blob_ids`・直近数ターンの会話履歴）を受け取る。「頭」の `head_pinned` ツールでは呼ばれない | 3段承認ゲート（静的ルール → 会話文脈付き Auto判断LLM → 回答者を指定した確認）、カスタム禁止ルール | `Allow` / `Ask(AskRequest)` / `Deny(reason)` |
| `after_tool` | ツール実行完了後（「頭」の `head_pinned` ツールを含む）、および拒否・取り消しで実行しなかったとき（結果に区別を付ける） | 監査ログ、メトリクス、観察 | なし（通知のみ） |
| `on_compact` | バックグラウンド会話圧縮の実行時（**コアの要約生成と並列に発火**）。対象メッセージ範囲 ID と、発言ごとの ID を付けた生ログ断片を受け取る。長い範囲は、発言の区切りで約 6,000 文字ごとに分けて順に渡す | エピソード記憶・`Mind`・ユーザー前提メモの抽出整理、長期熟成 `Slow Reflection`（ID 範囲に基づく冪等更新） | `Ok` / `Err`。コアはプラグインごとに処理済みの位置を持ち、`Err` の断片は次の圧縮でもう一度渡す。コアの要約の成否とは独立に進む |
| `on_action` | 設定・管理画面やクライアントから `POST /v1/plugins/{id}/action` が呼ばれたとき | プラグイン固有のリソース取得・編集（記憶・心・`SKILL.md` 一覧管理、監査ログ取得等） | 任意の JSON 応答 |
| `on_history_erased` | 履歴の全消去（`POST /v1/history/erase`）またはプラグインデータ初期化（`DELETE /v1/plugins/{id}/data`）のとき | プラグイン側ストレージからの物理消去。`scope` が `conversation`（履歴の全消去）なら会話由来のデータだけ、`all`（データ初期化）ならすべてを消す | `Ok` / `Err` |
| `on_companion_deleted` | コンパニオン削除時（または `?companion_id=` 付きデータ初期化時） | 該当コンパニオンの個別データの物理消去。全員で使う `Shared` の記憶と監査ログは残す | `Ok` / `Err` |

#### `on_stimulus` の決まり

- 受け取る種類を `kinds` に宣言します（例：`{ "event": "on_stimulus", "kinds": ["presence.observation", "node.event"], "critical": false }`）。宣言していない種類では呼ばないので、普段の返事は遅くなりません。
- 捨ててよくない種類に `Drop` を返したときは、`Continue` として扱い、警告を記録します。
- `Mutate` で書き換えた本文は、そのターンでモデルへ渡す文に使います。利用者の発言は、履歴と検索には[原文のまま残します](core-concepts.md#連続タイムラインmessages--companion_timelineと同席モデル)。

### 3-2. コアが強制する安全不変条件

承認の方針自体はプラグイン（高速静的ルール＋Auto判断LLM）と「頭」の判断が担い、普段の利用者に承認を意識させません。その前提として、`ene-host-kernel` は次の 5 つの不変条件を強制します。`on_stimulus` は `priority` の小さい順（同値はプラグイン ID 昇順）に前の結果を引き継いで実行します。`before_tool` の結果は実行の順番によりません（OS サンドボックスは各ツール／Node 実装が備える補助機構です）。

1. 拒否権（Veto）：`before_tool` の戻り値は `Allow` / `Ask` / `Deny` のみで、コアは全フックの判定のうち最も厳しいものを採ります。1 つでも `Deny` があれば拒否が確定し、ほかのフックの許可や、利用者・「頭」の回答でも覆りません。
2. Fail-Closed 区分：利用者が有効にしているプラグインの `critical: true` フック（例：承認プラグイン）が応答できないときは処理を進めません（`before_tool` は `Deny`）。一方、見守り選別などの `critical: false`（`advisory`）フックは一時的な未起動やタイムアウト時も警告ログを出して続行します。詳細は [3-5](#3-5-有効な-critical-プラグインが落ちているときの扱い) に示します。
3. 実行引数の凍結と会話・観測文脈の読み取り付与：フック鎖へ入る前に「対象（Node / プラグイン ID）・ツール名・正規化済み引数・実行スコープ」を `FrozenCall` として固定し、フック通過後に引数が差し替わらないことを保証します。あわせて `before_tool` には作業の目的・発端・直前ステップの画面/観測情報・直近会話ターン（`ToolApprovalContext`）を読み取り専用で添え、1 往復のまま高精度な自動スクリーニングを可能にします。
4. プラグイン管理境界と `on_stimulus` 改ざん禁止：プラグイン自体の導入・有効化・設定変更・データ消去は `presence` ロールの HTTP API のみが受け付け（特にネイティブ子プロセスを起動するプラグインの導入や `ene.approval` 無効化はローカル認可に限定）、AI のツールとしては公開しません。また `on_stimulus` の `Mutate` は本文のマスク・要約・メタデータ付与のみを許し、`kind`（`user.text` への偽装等）・`source`・`urgency` の上位昇格は拒否します。確認への返事はフックを通す前の原文で受け取ります。
5. 回答者の区別：確認要求の `answerer` が `user` のものは、利用者本人のカード操作（`POST /v1/interactions/{id}/answer`：カーネルが直接検証）か、確認を出した後に届いた本人の発言（`user.text`：発話 ID の実在と順序をカーネルが検証し、賛否意味解釈はモデルが担う）がなければ通しません。`companion` のものは「頭」が会話文脈から代わりに承認するか、迷う場合は `user` へ明示昇格させます。どちらにするかは確認を出すフックが決め、フックの間で分かれたときは `user` を採ります。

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

1. `before_tool` フック（標準は `ene-plugin-approval`）が、①高速静的ルール と ②Auto判断LLM（`approval.decision` → ホスト共通 `decision` → ホスト既定 `Language`、`policy_note` と会話履歴を含む `ToolApprovalContext` を参照）で即通過できない操作についてのみ `Ask` を返します。カーネルは `FrozenCall` と `WorkHarness` のチェックポイント状態と共に DB へ保存します。
2. `companion` は Auto判断LLM が「さらに『頭』の全会話文脈で同意有無を確かめたい」と判定したケース（または判定モデル未応答時の非 `external` 操作）です。カーネルは会話文脈を持つ「頭」に確認を求め、すでに利用者が同意していれば「頭」が `answer_interaction` で裏側承認して続行させます。同意が見当たらないか迷うときは、「頭」が `answer_interaction` の昇格アクション（`escalate_to_user`）を呼び、カーネルが当該 `Interaction` の `answerer` を `user` へ状態遷移させたうえで `interaction.open` を各 Presence へ配信し、コンパニオンの言葉で利用者へ尋ねます。
3. `user` はメール送信・SNS 投稿・決済・重要削除など、必ず利用者本人の意思確認を要する操作（および `companion` から昇格した操作）に使います。`approval_ui: true` の Presence へ `interaction.open` カードを出しつつ、コンパニオン自身の言葉で尋ねます（Node には `state.guard` `{ "interaction_pending": true }` のみを通知します）。利用者はカードを押すか、声・文字で自由に答えます。「頭」は返答の意味を読み取り、根拠にした事後発言の ID を添えて `answer_interaction` を呼びます。
4. カーネルが回答者を確かめ、回答を添えて `before_tool` をもう一度通します。承認プラグインはここで、広いスコープ（フォルダー単位・コマンドプレフィックス単位・アプリ単位・MCP サーバー単位）の一時許可またはルールを保存し、判定モデルを呼ばずに `Allow` を返します。カーネルは `FrozenCall` を実行し、`WorkSession` を続けます。

### 3-4. `before_turn` の構造化 2 スロット（プロンプトキャッシュ保護）

`before_turn` フックは会話履歴やユーザー入力を直接書き換えられません。以下の 2 スロットへの追記のみを許可し、プラグイン ID 昇順で決定的に結合することで LLM のプレフィックスキャッシュを維持します。
- `static_prefix`：端末切り替えをまたいでキャッシュされる静的先頭です（`Profile` の直後に配置。例：`Growth`・ユーザー前提メモ）。途中で変わっても、先頭は次の会話圧縮まで書き換えず、新しい本文は `dynamic_tail` 側で補います。
- `dynamic_tail`：ターンごとに変わる動的末尾です（現在日時・Presence の `body` カタログ・`SpeechGuide` に加え、`Mind`、自動想起 `Memory`、「手」専用の `Skill` 一覧・`context_memory`、`AmbientState`、滞留通知など）。会話履歴より後ろの最新入力直前にのみ一時配置し、過去の `turn_steps` 履歴には恒久焼き込みしないことで、過去ターンのプレフィックス不変性（KV キャッシュ・推論署名）を保ちつつ訂正された古い記憶が残り続けるのを防ぎます。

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

設定・管理画面で決まったページを持つ次の 4 種類は、型付き入出力契約を `ene-plugin-abi` で定め、ホストの型付き OpenAPI ルート（`/v1/memories`・`/v1/mind`・`/v1/skills`・`/v1/schedules`・`/v1/audit`）からその能力を宣言した有効中の `HostPlugin` へディスパッチします（あわせて OAuth ログインや拡張独自の操作向けに `POST /v1/plugins/{id}/action` も提供します）。これにより、記憶や承認の `HostPlugin` を Off にしたり別実装へ差し替えたりできる柔軟性と、OpenAPI の厳密な型安全性を両立します。

| 種類 | 対応する OpenAPI ルート | 扱うもの・操作名 |
| --- | --- | --- |
| `memory.v1` | `/v1/memories`, `/v1/mind/{companion_id}` | エピソード記憶・前提メモ・`Growth`（`kind` で分ける）と `Mind`：`memory.list`・`memory.update`・`memory.delete`・`mind.get`・`mind.update` |
| `skill.v1` | `/v1/skills` | `SKILL.md`：`skill.list`・`skill.get`・`skill.save`・`skill.delete` |
| `schedule.v1` | `/v1/schedules` | 予定：`schedule.list`・`schedule.save`・`schedule.delete` |
| `audit.v1` | `/v1/audit` | 監査ログ：`audit.list` |

- プラグインは `action_sets` に対応する種類と操作名を宣言します。一部だけでもかまいません。たとえば `memory.delete` がなければ、画面は一覧だけを出して削除のボタンを出しません。該当プラグインがオフのときは `409 plugin_disabled` を返します。
- 設定画面は、プラグインの ID ではなくこの宣言を見てページを描きます。
- 画面はすべて ene が描きます。プラグインが HTML を渡して独自の画面を出す方法は用意しません。

---

## 4. プラグイン専用ストレージ・秘密情報・確実な物理消去

プラグインが個別に 2 個目の SQLite DB を開いてトランザクション分断や FTS5 実装重複を起こさないよう、`ene-store` の単一 `rusqlite` DB を基盤とした名前空間付きストレージ API と、ファイル配置用ディレクトリの 2 層を `HostContext` で提供します。

どちらの層でも、保存するデータを「会話由来」（`conversation`）と「設定」（`settings`）に分けます。履歴の全消去で消えるのは会話由来だけです。

| 区分 | 当たるもの | KV・ハイブリッド索引での付け方 | 専用データディレクトリでの置き場所 |
| --- | --- | --- | --- |
| `conversation` | 記憶、心、`Growth`、ユーザー前提メモ、`context_memory`、コンパニオンが作業で覚えた `SKILL.md` | `data_class` を省略（既定 `conversation`） | `settings/` 以外のすべて |
| `settings` | 予定、承認ルール、監査ログ、利用者が自分で追加した `SKILL.md` | `data_class: "settings"` を付けて保存 | `settings/` の下 |

付け忘れたデータは会話由来として消えます。消したはずの会話が残るより、消えすぎる方を選びます。

1. 名前空間付き KV API（`storage.get / set / delete / list / compare_and_set`）：プラグイン ID と `data_class` で隔離されたキー・バリュー領域（`plugin_kv` テーブル）です。予定・承認ルール・`Mind`・`Growth`・前提メモ・監査ログなどはこれで完結します。この領域では、読んだ値から作った変更は `compare_and_set` で書き、読んだ後に利用者や別の処理が変えていれば書きません（次の検索インデックスには同じ仕組みがなく、後から書いたほうが残ります）。
2. 名前空間付きハイブリッド検索索引（`index.put / get / delete / search`）：プラグイン ID と `data_class`・`companion_id` で隔離された **日本語文字 unigram/bigram FTS5 ＋ メモリキャッシュ付き埋め込みベクトル検索基盤**（`plugin_index` テーブル）です。記憶プラグイン（`ene-plugin-memory`）は `ene-store` に直接依存することなく、1〜2 文字の日本語もヒットする高速ハイブリッド検索を利用できます。
3. 専用データディレクトリ（`<state>/plugins-data/<plugin_id>/`）：人間がエディタで直接開ける `SKILL.md` ファイル群や、ローカル推論プラグイン（`ene-plugin-local-runtime`）がダウンロードするエンジン・GGUF モデルファイルなど、実ファイル配置が必要な用途に使います。
4. 秘密情報（`type: "secret"`）：`SettingField` で `secret` と宣言された項目はホストのキーチェーン（Windows では `ME` 整合性保護された状態フォルダー内の DPAPI 暗号化ファイル）へ隔離保存され、設定一覧 API には「設定済みかどうか」しか返しません。外部子プロセス（MCP サーバーや単発 Hook）へは起動時の `env` のみで渡し、コマンドライン引数への展開は禁止します。
5. 原子的かつ確実な物理消去（`DELETE /v1/plugins/{id}/data` / `POST /v1/history/erase` / `on_companion_deleted`）：
   - すべての DB データ（コア履歴・`plugin_kv`・`plugin_index`）が単一の `rusqlite` DB 上で `plugin_id` と `data_class` を持って管理されているため、履歴全消去（`POST /v1/history/erase`）やプラグインデータ初期化（`DELETE /v1/plugins/{id}/data`）は、**プラグインが有効か無効かにかかわらず 1 つの `BEGIN IMMEDIATE ... COMMIT` トランザクションで 100% 原子的に一括消去**され、続けて全文検索の索引の作り直し（FTS5 の `optimize`。行を消しただけでは索引に単語が残る）、`PRAGMA wal_checkpoint(TRUNCATE)` と該当ファイル領域の削除およびメモリキャッシュ破棄を行います。
   - 会話データを持たないプラグイン（ローカル推論など）はマニフェストで `stores_conversation_data: false` を宣言し、履歴全消去時のファイル走査対象から外れます。プラグイン自体をアンインストールするときは専用データディレクトリも削除します。

---

## 5. 二層のプラグイン実装形態（In-Process Rust クレート群 ＋ 標準規格ベース `plugin.json`）

`deepseek-harness`（Cordis）・`Pi`・`Claude Code` の実績にならい、**ホスト内蔵のモジュール拡張（In-Process Rust `HostPlugin`）** と **再コンパイル不要のユーザー追加パッケージ（`plugin.json`）** を無理な双方向 `stdio` JSON-RPC で混ぜず、それぞれに最適な契約で構成します。

### 5-1. 組み込み Rust プラグイン（独立クレート `plugins/builtin/ene-plugin-*`）
標準のコア周辺機能はそれぞれ独立した Rust クレートとして、[3 つの契約](#役割ごとの-3-つの契約)（`Extension`・`ModelProvider`・`WorkHarness`）のうち必要な trait を実装し、`apps/ene-host` で配線します。ワークスペース内で依存してよいのは `ene-plugin-abi` と汎用インフラ部品（`ene-workspace` / `ene-sidecar`）、および外部標準ライブラリ（`rig-core` / `rmcp` / `agent-client-protocol` / `wgpu` 等）だけです。**カーネル内部・`ene-store`・他のプラグインクレートへの依存は Cargo の依存グラフ（および `cargo deny`）で物理的に禁止**されているため、どのプラグインを Off にしたり別実装へ差し替えたりしても他方が壊れません。また同一プロセス内であるため、`HostContext` 経由で `rig-core` のメッセージ型（推論署名リプレイ対応）と `BlobStore` 画像参照をゼロコピーで扱えます。

| 標準プラグインクレート | 主な役割 |
| --- | --- |
| `ene-plugin-approval` | Auto-First の `critical` `before_tool` 承認ゲート（おまかせ自動・慎重・全承認、会話文脈付き Decision Model `approval.decision` による Auto 安全確認と MCP ツール自動 3 分類、広い許可スコープ、サーバー別プリセット、プラグイン `SettingField` ルール設定）＋ `after_tool` 監査ログ（`audit.v1`） |
| `ene-plugin-memory` | 3 層人格の `Growth` / `Mind`、2 枠のユーザー前提メモ、エピソード `Memory`（`HostContext` の日本語ハイブリッド検索索引を利用）、Hermes 型 `SKILL.md` と `context_memory`、並列 `on_compact` 整理・長期熟成 `Slow Reflection`、`memory` / `skill_manage` / `context_memory` ツール（`memory.v1`, `skill.v1`） |
| `ene-plugin-perception` | `presence.observation`（画面・ウィンドウ見守り）・`node.event`（センサー・外部通知）・時間経過（ハートビート／アイドル）等の能動 `Stimulus` を対象とする `advisory`（`critical: false`）の `on_stimulus` 見守り・イベント選別（プライバシーマスク・重複/頻度制御・Decision Model `attention.triage` による軽量トリアージ、`local_only` の観測は要約だけを通す） |
| `ene-plugin-work` | 標準ツール実行ループ（固定メタツール段階的開示・複雑作業時の `skill_nudge`・作業の重さ別モデル枠 `work.light` / `work.standard` / `work.deep`）、および `agent-client-protocol` を用いる外部 ACP エージェントブリッジ（[5-6](#5-6-作業戦略workharnessの契約)） |
| `ene-plugin-providers` | `rig-core` をネイティブ活用するクラウド・互換 API プロバイダー（OpenAI / OpenAI 互換 / OpenRouter / Anthropic / Gemini / さくらの AI Engine / VOICEVOX 互換 / Raw STT 等） |
| `ene-plugin-local-runtime` | ローカル推論ランタイム（`llama-server`・`whisper-server`・`speech`・`voicevox`）のカタログ検証導入・任意 GGUF 登録・`wgpu` による GPU 検出・資源予算と子プロセス直接管理（ヘッドレス VPS 向けビルドでは Cargo feature `local-runtime` で除外可） |
| `ene-plugin-host-tools` | IANA `timezone` 対応の単発/定期スケジュール（`schedule.v1`）、ホスト側作業フォルダー（`ene-workspace` ＋ `~/ene` 軽量サンドボックス）、および外部 `plugin.json`（MCP サーバー・単発 1 往復 Hook）の実行ブリッジ |

### 5-2. 再コンパイル不要の外部パッケージ（`plugin.json`：MCP・ACP・単発 1 往復 Hook・`SKILL.md`）
利用者が設定画面や配置フォルダーから追加できる外部プラグインは、独自の双方向 `stdio` JSON-RPC を実装させるのではなく、`plugin.json` マニフェスト 1 つで以下の標準要素を束ねて配布・On/Off 管理できるパッケージ形式とします。

1. **宣言型 MCP サーバー（`mcp_servers`）**：公式 SDK `rmcp` を用い、ローカル `stdio` 子プロセスまたはリモート Streamable HTTP（OAuth 対応）の MCP サーバーを接続します（同梱の `web-search`（今のソースは `legacy/plugins/web-search`）もこの形式で動作します）。
2. **外部 ACP エージェント（`acp_agent`）**：公式 SDK `agent-client-protocol` を用い、Claude Code・Codex・OpenCode 等の外部エージェントを `WorkHarness` の選択肢として追加します。
3. **単発 1 往復の外部スクリプト／Webhook Hook（`hooks`）**：Python・TypeScript・Shell 等の任意言語でカスタム承認ガードレール・監査転送・イベントマスク・プロンプト追記を足せるよう、**双方向コールバックを持たないシンプルな 1 往復 JSON 入出力**（コマンドの `stdin → stdout` またはローカル HTTP POST）として `on_stimulus` / `before_tool` / `after_tool` / `before_turn` フックを開放します。
4. **同梱スキルと宣言的設定（`skills/` ＋ `settings`）**：`SKILL.md` 手順書の同梱と、`SettingField`（`secret` のキーチェーン隔離と `${setting.*}` / `${secret.*}` 環境変数展開）を統合します。

### 5-3. `plugin.json` パッケージの配置とマニフェスト例
- 配置と導入：`<state>/plugins/<id>/plugin.json`（同梱は `<exe>/host-plugins/<id>/`）に配置し、管理 API（`POST /v1/plugins/install`）から zip で取り込み可能です（パストラバーサル・シンボリックリンク・サイズ上限を検証。なおローカルで子プロセスを起動する `stdio` `mcp_servers`・`acp_agent`・コマンド `hooks` を含むパッケージの導入はローカル認可に限定し、リモート端末からは宣言的リモート MCP や `SKILL.md` パッケージのみ許可します）。最初から同梱されているオプションプラグイン（Web 検索等）は初期値オフですが、利用者が能動的に追加導入したプラグインはその場で有効化されます。
- 宣言型 MCP ＋ 単発 Hook パッケージのマニフェスト例（`legacy/plugins/web-search/plugin.json` 互換）は次のとおりです。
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
- 単発 1 往復 Hook を持つカスタムガードレールパッケージの例は次のとおりです。
  ```jsonc
  {
    "id": "custom-policy-guard",
    "name": "カスタム承認ガード",
    "version": "1.0.0",
    "hooks": [
      {
        "event": "before_tool",
        "critical": true,
        "timeout_ms": 5000,
        "command": ["python3", "./guard.py"]    // stdin に BeforeToolInput JSON を受け取り、stdout に BeforeToolVerdict JSON (Allow/Ask/Deny) を 1 回返して終了（または url: "http://127.0.0.1:..."）
      }
    ]
  }
  ```

### 5-4. ライフサイクルとサーキットブレーカー
- **ライフサイクル**：有効化時に組み込み `HostPlugin::initialize` を呼び、常駐 MCP サーバー等の子プロセスは `ene-sidecar`（プロセスグループ / Windows Job Object）内で起動します。設定変更・無効化・削除時は `shutdown` の後にプロセスツリーごと確実に回収します（アップデートや設定変更で既存の承認ルールを自動剥奪することはしません）。
- **クラッシュとサーキットブレーカー**：外部子プロセスやフックが失敗・タイムアウトした場合、実行中だった呼び出しは「成否不明」またはエラーとして終了（自動再実行しない）し、`critical` フックは即座に Fail-Closed（拒否）として機能します。常駐 MCP 子プロセス等の再起動は指数バックオフ（1 秒・2 秒・4 秒…）で行い、**一定回数（例：5 分以内に 5 回）連続失敗した場合はサーキットブレーカーが発動して再起動を中止**し、「障害中」として理由を状態同期でクライアントへ通知します。設定は有効のまま変えないため、`critical` フックの対象は実行されません（[3-5](#3-5-有効な-critical-プラグインが落ちているときの扱い)）。

### 5-5. 将来の WASM アダプター余地
`ene-plugin-abi` のフック入出力（`HookInput` / `HookOutput`）やツール定義はシリアライズ可能なデータ型として保たれているため、将来ポータブル配布や強いサンドボックスを備えたインプロセス拡張が求められた際は、カーネルや既存プラグインを変更せずに **WASM Component Model（WASI 0.3 / WIT）アダプター**を 1 クレート追加して同じ `HostPlugin` 契約へ接続できます。

### 5-6. 作業戦略（`WorkHarness`）の契約
「手」の進め方は `HostPlugin` の `WorkHarness` 能力（標準は `ene-plugin-work`）が受け持ちます。

| 向き | メソッド | 内容 |
| --- | --- | --- |
| Kernel → Plugin | `work_start` | 1 回の `WorkRun` を始める。`run_id`・指示・使えるツール・モデル枠・`before_turn` が添えた手順書一覧と環境メモ・前回保存した継続状態を渡す |
| Kernel → Plugin | `work_input` / `work_cancel` | 実行中の追加指示／中断 |
| Plugin → `HostContext` | `tool_call` | ツールを実行する。Host プラグイン・MCP・`Node` のどれでも、フックと承認を通る |
| Plugin → `HostContext` | `tool_search` / `tool_load` | 段階的開示の固定メタツールから呼ばれ、必要なツールのスキーマを検索・取得する |
| Plugin → `HostContext` | `work_report` / `work_ask` | 途中経過を伝える／利用者へ質問する。どちらも「頭」がコンパニオンの言葉で伝える |
| Plugin → `HostContext` | `work_save_state` | 次の `WorkRun` や再起動の後へ引き継ぐ状態を保存する（`tool_call` が確認待ちに入った際は、同一ステップ内の確定済み並列 `tool_calls` 結果を含むチェックポイント保存を必須とする） |
| Plugin → `HostContext` | `work_finish` | 結果を返して `WorkRun` を終える |

- モデルは `HostContext` の `rig-core` ネイティブ呼び出し窓口で使います。API キーはプラグインへ渡しません。応答の `AssistantMessage`（推論署名・生成元情報を含む）と `BlobStore` 画像参照は、損失なくそのまま次のステップや `WorkRun` へ引き継がれます（[推論の持ち回り](models.md#7-2-推論の持ち回り)）。
- 呼び出しはすべて `run_id` に結び付けます。受け持っていない、または終わった `WorkRun` からの呼び出しは断ります。
- **外部の ACP エージェント**は、`ene-plugin-work` の ACP ブリッジ（`agent-client-protocol` クレート使用）がこの契約へ読み替えます。ene のツールは 1 つの MCP サーバーとして `session/new` で渡し、エージェントからの `session/request_permission` は `before_tool` へ回します。どの ACP エージェントもそのまま動きます。ただし、エージェントが自前のツールを許可を求めずに使った分は、ene の承認にも監査にも現れません。接続の設定画面でそのことを示します。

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
