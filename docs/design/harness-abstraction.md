# エージェントループ・Work Harness の抽象化設計（仮決定）

> **ステータス**: 仮決定（設計方針の合意メモ）。実装を進めながら細部の違和感やエッジケースが見つかった場合は、この文書を随時見直して更新します。**後方互換性は考慮しません**（旧 `ModelSelection` 1 軸の作業割り当てや `Connection::Agent` の互換維持は不要とします）。

この文書は、「頭（対話＋Quick Reply）」と「手（作業ハーネス）」のエージェント実行ループの分離、Prompt Cache を保護する設計、および **Work Harness の抽象化** をまとめたものです。

- 関連文書: [根本概念アーキテクチャ](core-concepts.md)・[モデルプロバイダの抽象化設計](provider-abstraction.md)・[ツール・Node・承認エンジンの抽象化設計](tool-and-approval-abstraction.md)・[プラグイン拡張の設計](plugins.md)

---

## 1. 解決したい現状の課題

| 課題 | 現行で起きていること |
| --- | --- |
| **Provider 層へのループ混入** | `Model::respond()`（`apps/ene-host/src/model/response.rs`）の中にマルチラウンドのツールループ・コンテキスト切り詰め・画像フレーム管理が同居しており、Dialogue と Work が同じ関数に相乗りしている |
| **Quick Reply の文脈分断とツール漏れ** | 単発 1-shot でツール結果を破棄しているため、ツール実行後の自然な一言や Head への実行済み行動の引き継ぎができない。また `capability.dialogue` 全体が渡るため確認が必要なプラグインツールまで露出している |
| **ACP 優先による Work Harness 未抽象化** | `work/runner.rs` 先頭で `if connection.kind == Agent` と分岐しており、標準の作業ループ・自作ハーネス・外部 ACP エージェントを対等に扱う `WorkHarness` 抽象がない |
| **ハーネスとモデルの 1 軸混在** | コンパニオンの作業設定が「作業モデル」か「エージェント接続」の択一になっており、「自作ハーネス × 好きな作業用 LLM」の組み合わせができない |

---

## 2. 設計方針（4 つの柱）

1. **Provider 層からエージェントループを分離する**: `LanguageModel` は純粋な 1 回の推論（`stream` / `complete`）だけを担い、ツール呼び出しループは上位の「頭」と「手」がそれぞれの目的に特化して持つ。
2. **「頭（Dialogue）」と「手（Work）」を明確に分ける**: 「頭」はユーザーとのリアルタイム対話・音声・記憶/予定/スキル/手の管理に特化し、重い外部ツール（MCP / Workspace / 画面操作）は「手」に任せる。
3. **Quick Reply は「頭」内部の Bounded Fast-Loop とし、Prompt Cache を構造で守る**: 共通の `DialogueLoop` 基盤でラウンド数と時間上限を厳格に絞り、実行済み行動を Head へ構造化ハンドオフする。
4. **Work Harness も Provider / Tool と同じ「Registry ＋ Spec ＋ Trait」で統一する**: `BuiltinHarness` にもホスト内部への裏口を許さず（Dogfooding）、すべてのハーネスが同じ `WorkContext` API 上で動く構造にする。

---

## 3. 「頭（DialogueEngine）」と Quick Reply の設計

「頭（DialogueEngine）」への入力はすべて **目（Perception & Attention 層）を経由した統一 `Stimulus`** とし（[core-concepts.md](core-concepts.md#③-目perception--attention-層全-stimulus-の感覚注意層)）、表情・モーション・視線などの身体表現は **インライン Expression タグ**（[core-concepts.md](core-concepts.md#②-tool行為道具と-expression身体表現演出の分離)）で発話ストリームと同期して出力します。

### 3-1. `DialogueLoop` 共通基盤（Quick Reply ＋ Head）

Quick Reply を雑な単発特例にせず、**`DialogueEngine` 内部の共通 `DialogueLoop` を「予算・ツール権限・時間制約」で使い分ける** 構造にします。なお、表情・モーション等の基本表現が Expression タグへ分離されたため、**Quick Reply は相槌＋表情・仕草だけならツール呼び出しなしの 1 ストリームで完結**します（ツールが必要な拡張ケースでも最大 2 ラウンド＋厳格なタイムバジェットに制限）。

| 軸 | Quick Reply（初動フェーズ / Bounded Fast-Loop） | Head（メイン対話） |
| --- | --- | --- |
| **ループ上限** | 基本 **1 ストリーム完結**（表情・仕草は Expression タグで同時出力）。ツール許可時でも最大 2 ラウンド＋厳格なタイムバジェット（例: 1.5〜2 秒） | 通常ラウンド上限 |
| **使えるツール** | 基本なし（必要時のみ承認不要・即時完結の読み取りツールに限定） | **`Scope::Dialogue`**（`work` / `schedule` / `memory` / `skill` / `watch` ＋ 複雑引数の空間操作など） |
| **文脈の引き継ぎ** | **発話テキスト＋出力した Expression（および実行済みツールがあればその要約）を構造化して Head へハンドオフ**し、二重実行を防ぐ | Quick Reply が開いた音声ストリームと行動を引き継いで本編を応答 |

### 3-2. Prompt Cache Hit を守る 3 原則

LLM の Prompt Cache（Anthropic / OpenAI / Gemini / llama.cpp KV キャッシュ）は **先頭からの完全一致（Prefix Match）** で機能するため、プロンプト構造を次の 5 層で固定します。

```text
[1. System Prompt (完全固定)]         ← Profile(不変) + Growth(長期熟成のみ変化) + 共通規則
[2. Tool Definitions (固定・ソート済)] ← ToolRegistry が正規 ToolId 順で安定出力 (Progressive Disclosure対応)
[3. Summary / 会話履歴 (後方追記のみ)] ← 過去メッセージは書き換えない
─── ここまでがキャッシュヒット領域（Static / Append-only Prefix） ───
[4. Dynamic Context (Mind / AmbientState / 記憶想起 / オンラインNodeカタログ / Quick Reply指示)]
[5. Latest Stimulus / User Input]
```

1. **ツール定義の安定化**: `ToolRegistry` が常に正規 `ToolId` 順で出力し、端末状態の一時変化で定義を出し入れせず `Unavailable` を活用することで Prefix の破壊を防ぐ。
2. **別モデル / 同一モデルでのキャッシュ戦略**:
   - Quick Reply と Head が **別モデル** の場合: 独立した `cache_key`（`companion:quick_reply` / `companion:dialogue`）でそれぞれの連続ターン＋ラウンド 2（ツール結果反映）のキャッシュを効かせる。
   - **同一モデル** の場合: ツール定義の差分による Head 側のキャッシュミスを防ぐため、`DialogueEngine` 側で「ツール定義を揃えて末尾の Dynamic Context で制御するか、別キャッシュとして扱うか」を明示的に管理できるようにする。
3. **Quick Reply ラウンド 2 の低レイテンシ化**: ラウンド 1 で `[Prefix] + [Input]` がキャッシュされるため、ツール実行後のラウンド 2 はツール結果の数十トークンだけの prefill で高速に完了する。

---

## 4. 「手（WorkManager ＋ HarnessRegistry ＋ WorkHarness）」の設計

### 4-1. 全体構造

`WorkManager`（セッション管理・Run キュー・キャンセル・停滞監視・結果保存）は、具体的な作業の進め方を知らず、**`HarnessRegistry` から解決した `trait WorkHarness` だけ** を呼び出します。

```mermaid
flowchart TB
  HEAD["頭: DialogueEngine<br/>(内部に QuickReply + Head を持つ)"]
  WM["WorkManager (ene-host)<br/>・WorkSession / Run キュー管理<br/>・キャンセル・停滞監視・履歴保存<br/>・WorkContext を構築して渡すだけ"]

  subgraph HReg["HarnessRegistry（出どころを吸収）"]
    SPEC["HarnessSpec<br/>・id: HarnessTypeId<br/>  (builtin:default / plugin:&lt;id&gt;:&lt;name&gt; / external:acp)<br/>・origin: Builtin | Plugin(id) | External<br/>・requires_model: bool<br/>・settings: Vec&lt;SettingField&gt;"]
    TRAIT["trait WorkHarness<br/>・spec() -> &HarnessSpec<br/>・run(ctx: WorkContext, req: WorkRequest) -> Result&lt;WorkReport&gt;"]
    SPEC --- TRAIT
  end

  subgraph Impls["すべて対等な WorkHarness 実装"]
    H1["builtin:default (ene 標準ハーネス)<br/>※特権なし！プラグインと同じ WorkContext のみを使用"]
    H2["plugin:&lt;id&gt;:&lt;name&gt; (自作ハーネスプラグイン)<br/>※作業戦略（調査特化 / 検証ループ等）を差し替え<br/>※API キー不要・承認と Hook は ene が一元強制"]
    H3["external:acp (外部 ACP アダプタ)<br/>※requires_model: false<br/>※McpBridge によるツール公開と承認連携を利用"]
  end

  HEAD -- "work ツールで依頼 / 更新 / 停止" --> WM
  WM --> HReg
  HReg --> H1
  HReg --> H2
  HReg --> H3
```

### 4-2. ハーネスへ渡す共通窓口：`WorkContext`（5 つの能力）

組み込み・プラグイン自作・外部 ACP のいずれであっても、ホストとやり取りする能力は次の **5 つ** に集約します。

| `WorkContext` の能力 | 内容 | `builtin:default` / 自作プラグイン | `external:acp` |
| --- | --- | --- | --- |
| **1. `tools`** | `ToolRegistry(Scope::Work)` ＋ `ToolExecutor`（複数 Node を横断可能・Progressive Disclosure 対応。外部プロセスへは `McpBridge` で公開し、承認と Hook は常に ene 側が強制） | ◎ 使う | ◎ 使う（任意） |
| **2. `model`** | `WorkContext::model(Tier::Light \| Standard \| Deep)` を通じてコンパニオンの作業用 `LanguageModel` を提供（頭からの依頼時・サブエージェント起動時に重さに応じて切替。ハーネス側は API キー不要） | ◎ 使う | —（自前 LLM を使用） |
| **3. `mind`** | 3 スコープ（`Companion` / `Shared` / `Context`）の記憶検索（読み取り専用）・`Mind` 参照・`SkillRegistry`（学習済み＋プラグイン同梱） | ◎ 使う | △（拡張対応時のみ） |
| **4. `report`** | 途中経過・質問・完了を **`Stimulus` として「目 → 頭」へ通知** ＋ 生存通知（`touch_work`）。完了・失敗後はホスト側の `Work Reflection` へ渡す | ◎ 使う | ◎ 使う |
| **5. `session_state`** | 同一 `WorkSession` 内の継続状態（作業履歴・チェックポイント・外部セッション ID 等。※特定 Node には固定しない） | ◎ 使う | ◎ 使う |

### 4-3. `BuiltinHarness` の Dogfooding 原則

- **`builtin:default`（ene 標準ハーネス）も `Actor` や SQLite DB への直接アクセスを禁止し、`WorkContext` の公開 API だけで実装する。**
- これにより、標準ハーネス自体を計画・コンテキスト圧縮・画像フレーム管理・リトライなどを備えた本格的な作業ハーネスとして育てながら、同時に「自作プラグインハーネスが標準ハーネスと 100% 同じ能力で動くこと」を構造的に保証できる。

### 4-4. 作業割り当て（2 軸 × 3 段階ギア・ホスト既定＋キャラ任意上書き）

作業設定は **ホスト全体の既定（`Default Work`）** として持ち、実務特化キャラなど変えたいコンパニオンだけが個別に上書きします（[core-concepts.md](core-concepts.md#⑤-ホスト設定とコンパニオン設定の境界モデル割り当て)）。

設定の中身は **「どのハーネスを使うか」×「（必要なら）作業の重さに応じた 3 段階ギア（`Light` / `Standard` / `Deep`）」** で構成し、会話・判定系統（`Fast` / `Decision`）とは独立させます。

```proto
message WorkTier {
  ModelSelection model = 1;           // モデルと params_json（思考量 reasoning_effort 等を含む）
}

message WorkAssignment {
  string harness_type = 1;            // 例: "builtin:default", "plugin:acme:research", "external:acp"
  string harness_options_json = 2;    // HarnessSpec.settings に対応する設定値（ACP接続ID等も含む）
  // HarnessSpec.requires_model == true のとき使用。
  // Light / Deep 未設定時は Standard → Dialogue へフォールバック（Fast へは落とさない）。
  optional WorkTier light = 3;
  optional WorkTier standard = 4;
  optional WorkTier deep = 5;
}
```

- **頭からの依頼時**: 依頼内容の重さに応じて `Light` / `Standard` / `Deep` を指定して作業を開始する。
- **サブエージェント起動時**: ハーネス自身が `WorkContext::model(Tier)` を使い、単純な探索・要約サブエージェントには `Light`、複雑な設計・原因究明サブエージェントには `Deep` を割り当てる。
- **作業振り返り（`Work Reflection`）**: 作業完了・失敗後の振り返りは、専用モデル枠を設けずそのコンパニオンの `Dialogue` モデルで行う。
- `external:acp`（`requires_model = false`）のときはモデルギア欄を出さない。

---

## 5. 4 つの柱の全体マップ（プラグインとの対応）

Provider・Tool＆Node・Approval・Agent Loop＆Harness の 4 つが、すべて **「`Registry` ＋ `Spec` ＋ 役割 `trait` ＋ 共通インフラ」** という同一パターンで揃います。

```mermaid
flowchart TB
  P1["柱1: Provider 層<br/>ProviderRegistry / ModelProvider<br/>→ Language / Embedding / SpeechStream / Transcriber / Installer"]
  P2["柱2: Tool & Node 層<br/>Node (host / device) ＋ ToolSource (共通 ene-workspace / ene-mcp)<br/>→ ToolRegistry → ToolExecutor"]
  P3["柱3: Approval 層<br/>PermissionIntent (自己申告)<br/>→ Pre-Hook → 純粋ルール → Auto判定 → ユーザー確認"]
  P4["柱4: Agent Loop / Harness 層<br/>頭: DialogueEngine (QuickReply Fast-Loop + Head)<br/>手: WorkManager → HarnessRegistry → WorkHarness (WorkContext)"]

  P1 --> P4
  P2 --> P3
  P3 --> P2
  P2 --> P4
```

| プラグインが追加する要素 | 接続先（すべて組み込みと対等） |
| --- | --- |
| ホストプラグイン `providers`（`api` / `command`） | `ProviderRegistry`（`plugin:<id>:<prov>`） |
| ホストプラグイン `mcp_servers`（Web 検索含む） | `Host Node` の `McpSource`（`ene-mcp` 経由） |
| ホストプラグイン `harnesses` / `agents` | `HarnessRegistry`（`plugin:<id>:<name>` / `external:acp`） |
| ホストプラグイン `hooks` | `ToolExecutor` / Approval Stage 1（制限強化のみ）＋ ライフサイクルイベント |
| クライアントプラグイン JS / `mcp_servers` | `Client Node` の `DeviceToolRegistry`（`DeviceToolSource`） |

---

## 6. 実装しながら検証・見直しするポイント（仮決定メモ）

1. **`PluginHarness` の通信プロトコル詳細**: `WorkContext`（`model` / `mind` / `report` / `session_state` ＋ `McpBridge` ツール）をプラグイン子プロセスへ渡す具体的なプロトコルを、専用 JSON-RPC にするか ACP + `_ene/*` 拡張に寄せるか。
2. **Quick Reply と Head が同一モデル時のキャッシュ制御**: ツール定義を完全一致させて Head で KV キャッシュを 100% 再利用する運用と、独立 `cache_key` 運用の実測レイテンシ比較。
3. **Quick Reply のツール実行タイムアウト**: タイムバジェット超過時に実行中の即時ジェスチャーをキャンセルするか、完了を待たずに Head へ移行するか。
4. **`BuiltinHarness` の具体的な拡張機能**: コンテキスト圧縮戦略・サブステップ計画・ツール出力の切り詰めルールなど、標準ハーネス固有のチューニング。

---

## 7. 現行実装との差分と既知の問題（2026-12-22 時点）

この設計はまだ実装されていません。§1 の課題（`model/response.rs` の `respond()` に同居するツールループ、`work/runner.rs` 冒頭の `ProviderKind::Agent` 分岐）は main に残っています。

PR スタックの検証と Windows 実機確認で、この設計に関わる次の問題が見つかっています。詳細と段階計画は [抽象化設計の実装着手計画](implementation-plan.md) を参照してください。

- **ene 自身の設定画面が開いていると画面操作に失敗する**（B2）: メモ帳への入力の依頼が「設定画面か確認のカードが開いたまま」で失敗し、設定画面を閉じて頼み直す必要があった。`WorkContext`（§4-2）に、画面操作の前に ene のウィンドウを退避する準備か、失敗理由を具体的に返す仕組みを持たせる。
- **重い外部ツールの実行経路**: 実機確認では、対話ポッドからの依頼で `plugin.computer-use` の承認カードが出た。§2 の方針（画面操作などの重いツールは「手」に任せる）に照らして、この呼び出しが「頭」と「手」のどちらから行われたかを、段階 3 の着手時にログで確かめる（現状のログからは判別できなかった）。
