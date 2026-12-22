# ツール・Node・承認エンジンの抽象化設計（仮決定）

> **ステータス**: 仮決定（設計方針の合意メモ）。実装を進めながら細部の違和感やエッジケースが見つかった場合は、この文書を随時見直して更新します。**後方互換性は考慮しません**（旧 `ProviderKind::Search`・`external_N` 連番・`TARGET_KEYS` 照合・旧ルール形式の互換維持や移行は不要とします）。

この文書は、ホスト・クライアント・プラグインにまたがる **ツール実行基盤（Tool）**、実行場所を統一する **Node モデル**、および **承認エンジン（Approval Engine）** の抽象化設計をまとめたものです。

- 関連文書: [根本概念アーキテクチャ](core-concepts.md)・[モデルプロバイダの抽象化設計](provider-abstraction.md)・[エージェントループ・Work Harness の抽象化設計](harness-abstraction.md)・[プラグイン拡張の設計](plugins.md)・[設定の API を作り直す変更計画](settings-service.md)

---

## 1. 解決したい現状の課題

現行の実装には、以下の構造的な歪みがあります。

| 課題 | 現行で起きていること |
| --- | --- |
| **ツール経路の 6 系統分裂** | Dialogue 組込・Work 組込・Host Workspace・Web Search・Host MCP（手動＋プラグイン）・Device Capability（本体＋Client JS＋Client MCP）が別々の名前空間と手書き分岐で動いている |
| **承認・Hook パイプラインの重複と不整合** | `authorize` / `before_tool` / `verify` / `observe_tool` が 5 箇所に散在し、Host MCP だけ承認前に `before_tool`、他 4 箇所は承認後に `before_tool` という順序ズレが起きている |
| **ホストプラグイン MCP の偽装** | プラグインの `mcp_servers` を `id = "plugin.<id>.<server>"` の偽 `Connection` に変換して混ぜ込み、再検証時に `starts_with("plugin.")` で分岐している |
| **`web-search` の特別扱い** | 純粋な外部ツールであるにもかかわらず、`ProviderKind::Search`・`web_search.rs`（5 社分の独自 HTTP 実装）・専用 UI カードが別系統で存在する |
| **Host / Client Workspace の二重実装** | どちらも同じ `ene-workspace` クレートを使いながら、ツール名・スキーマ生成方法・画像読み取り対応が分裂している |
| **承認モデルの弱さとハードコード** | `policy.rs` が `TARGET_KEYS` のキー名当てずっぽうで対象を拾い、クライアント側 `window/approvals.rs` に操作名のハードコード翻訳表がある |
| **ホストとクライアントの断絶** | ホスト側ツールとクライアント側ツールが別概念になっており、クライアント切替でツール一覧が大きく揺れる。また `rmcp` クライアント実装もホストとクライアントで重複している |

---

## 2. 設計方針（5 つの柱）

1. **Node モデルによる実行場所の統一**: ホスト自身（`node/host`）と各クライアント端末（`node/device:<id>`）を対等な「実行先（Node）」として抽象化する。Workspace も MCP も「どの Node で動くか」の違いに整理する。
2. **特例の廃止と共有クレート化**: `web-search` 特例を廃止して MCP に統一する。`ene-workspace` に共通ツールセットを集約し、共通 MCP クライアント（仮称 `ene-mcp`）でホスト・クライアント間の重複を解消する。
3. **`ToolSource` → `ToolRegistry` → `ToolExecutor` の 3 層化**: 供給元・公開名管理・実行パイプラインを分離し、すべてのツール実行を `ToolExecutor` の 1 本道に集約する。
4. **2 フェーズ実行による TOCTOU 防止の構造化**: ツールが `prepare()` で引数検証・正規化・`PermissionIntent` 構築を行い、`ToolExecutor` が必ず 1 アクターターン内で `authorization.verify()` と `commit_on_actor()` をセット実行する。
5. **`PermissionIntent` 自己申告 ＋ 4 ステージ承認エンジン**: キー名当てずっぽうを廃止し、ツールがリスク・対象リソース・グループ・人間向け要約を自己申告する。Pre-Hook は承認本体の代替ではなく「制限を強めることだけできる」フィルターとして分離する。

---

## 3. 全体アーキテクチャ

```mermaid
flowchart TB
  subgraph Nodes["実行場所の統一（すべて対等な Node：複数同時オンライン）"]
    direction LR
    N_HOST["Host Node (node/host)<br/>・組込ツール (memory / skill / schedule / work / progress / mind_*)<br/>・共通 ene-workspace<br/>・手動 MCP / ホストプラグイン MCP (Web 検索も統合)"]
    N_CLIENT["Device Node 群 (node/device:&lt;id&gt;)<br/>・PC / スマホ / センサー専用 / 特殊表示 Node 等<br/>・各 Node が固有のツール群（workspace / screen / プラグイン等）を登録<br/>※表情・モーション等の身体表現は Presence の Expression へ分離"]
  end

  subgraph Core["ene-host 共通ツール基盤"]
    REG["ToolRegistry<br/>・Scope 別集約 (Dialogue / Work / Bridge)<br/>・内部＝外部 1 対 1（Node ごとに固有ツールを保持）<br/>・Progressive Disclosure（少数時は全展開、閾値超え時は軽量カタログ＋tool_search/node_load）<br/>・Deny 確定ツールの事前除外 / 非対応能力は Unavailable(reason)<br/>・正規 ToolId 順で固定ソート (Prompt Cache 保護)<br/>・正規 ID ⇔ LLM 公開名 の双方向変換"]

    EXEC["ToolExecutor（全ツール唯一の実行パイプライン）<br/>1. Availability 確認<br/>2. prepare(CallScope, raw_args) → PreparedCall / PermissionIntent<br/>3. Stage 1: before_tool Hook (正規化 args 渡し・制限強化のみ)<br/>4. Stage 2-4: Approval Engine (ルール → Auto → ユーザー確認)<br/>5. 1 アクターターン内で verify + claim/touch_work + commit_on_actor<br/>6. アクター外 finish() → ToolOutput { text, frame } / ToolError<br/>7. after_tool Hook & 監査"]
  end

  subgraph Shared["共有クレート"]
    direction LR
    C_WS["ene-workspace<br/>共通 WorkspaceToolSet"]
    C_MCP["ene-mcp<br/>共通 MCP クライアント"]
  end

  subgraph Consumers["使う側（ハーネス非依存）"]
    direction LR
    U1["DialogueEngine (QuickReply / Head)"]
    U2["WorkHarness (Builtin / Plugin / External)"]
    U3["McpBridge (汎用外部公開口)"]
  end

  C_WS -.-> N_HOST
  C_WS -.-> N_CLIENT
  C_MCP -.-> N_HOST
  C_MCP -.-> N_CLIENT

  Nodes --> REG --> EXEC
  U1 --> EXEC
  U2 --> EXEC
  U3 --> EXEC
```

---

## 4. Node モデルと供給元（`ToolSource`）

### 4-1. Node による実行場所の抽象化

ホスト自身と接続中のクライアント端末・各種機器をすべて対等な **Node** として扱います（対面の場である **`Presence`** との役割分離の詳細は [core-concepts.md](core-concepts.md#①-presence対面の場と-node作業場の-2-ロール分離) を参照）。

- **複数同時オンライン・異種 Node 前提**: Host Node（常駐）・PC・スマホ・ファイル I/O を持たないセンサー専用 Node や特殊表示 Node まで、すべて同じ `Node` として扱う。
- **作業セッション（`WorkSession`）は特定 Node に縛らない**: 1 つの作業の中で複数 Node を自由に横断し、Node A → Node B のデータ受け渡しができる。
- **内部＝外部 1 対 1 ＋ Progressive Disclosure**:
  - 内部でも LLM 公開名でも「各 Node が自分の固有ツールを持つ」構造で完全に揃える（無理な共通ツール統合は行わない）。
  - ツール総数が少ないときは全 Node のツールをそのままフル JSON Schema で展開し、Node や MCP が増えて閾値を超えたときは「コアツール（`tool_search` / `node_load` 等）＋全オンライン Node の軽量カタログ」を初期提示して、作業中の任意のタイミングでオンデマンド展開する。
- **承認 `receiver` の統一**: すべてのツール呼び出しが `node/<node_id>/<source>` 体系に揃うため、複数 Node が増えても承認境界が一貫する。

### 4-2. 供給元 `trait ToolSource`

| 供給元 | 担当するツール | 備考 |
| --- | --- | --- |
| `BuiltinSource` | Dialogue 組込（`work`, `schedule`, `memory`, `skill`）、Work 組込（`progress`, `skill`, `memory_search`, `mind_read`） | 承認不要（`CallGate::Direct`）だが Hook は通過 |
| `WorkspaceSource` | `ene-workspace` 共通の `read`, `write`, `edit`, `grep`, `find`, `ls`, `shell` | Host Node 上で動作（Client Node の Workspace と同一ツールセット） |
| `McpSource` | 手動設定 MCP（HTTP / Stdio）およびホストプラグイン同梱 MCP（`mcp_servers`） | **Web 検索もここに統合**（`ProviderKind::Search` / `web_search.rs` / 専用 UI を廃止）。偽 `Connection` 生成と `starts_with("plugin.")` 分岐を廃止 |
| `DeviceSource` | アクティブ端末が申告した `Capability` 群（本体機能・端末 Workspace・クライアントプラグイン JS / MCP） | 端末側の `DeviceToolRegistry` と対称に接続 |

> **ホストプラグインのツール提供方式**: 業界標準（Claude Code / Cursor / Goose 等）に合わせ、ホストプラグインからのツール追加は **MCP（`mcp_servers`）に統一** する。性能面は常駐子プロセス stdio JSON-RPC で独自実装と同等であり、ene 固有の露出メタデータが必要になった場合は `plugin.json` 側で宣言して `McpSource` が `ToolSpec` に載せる。

---

## 5. ツール定義・名前空間・`ToolRegistry`

### 5-1. `ToolSpec` と `ToolAvailability`

```rust
pub(crate) struct ToolSpec {
    /// 正規 ID（システム内部・Hook・監査で一貫して使用）
    pub id: ToolId,
    pub description: String,
    pub input_schema: serde_json::Value,
    /// 露出スコープ（QuickReply / Dialogue / Work / Bridge）
    pub scopes: ToolScopes,
    /// モデル能力等の前提条件（例: requires_image_input）
    pub requirements: ToolRequirements,
}

pub(crate) enum ToolAvailability {
    Available,
    /// LLM には不可理由を説明として見せ、呼ばれたら prepare 前に即 Unavailable を返す
    Unavailable { reason: String },
}
```

- 現行の `work/tools.rs` / `work/device_tool.rs` にある `"desktop.input"` ハードコードを廃止し、`ToolSpec.requirements` と `ToolAvailability` で一般化する。
- `ToolRegistry` は必ず **正規 `ToolId` 順で固定ソート** してツール定義を出力し、Prompt Cache の Prefix 一致を守る。
- 機械的ルールで `Deny` が確定しているツールは `ToolRegistry` 構築時点で LLM へ露出させない（事前除外）。

### 5-2. 正規 `ToolId` × 承認 `Action` × LLM 公開名（2 層分離）

多くの LLM API はツール名に `^[a-zA-Z0-9_-]{1,64}$`（ドット不可・64 文字上限）を課す一方、正規 ID 自体を単一 `_` にすると名前空間の境界が衝突して承認バインディングが壊れます。そのため、**正規 ID（ドット区切り）と LLM 公開名（Wire Name）を `ToolRegistry` の境界で 2 層分離**します（`external_1` 連番は廃止）。

| ツール種別 | 正規 `ToolId`<br>*(Registry / Hook / 監査)* | `PermissionIntent.receiver`<br>*(承認ルール用)* | `PermissionIntent.operation`<br>*(承認ルール用)* | LLM 公開名 (Wire Name)<br>*(LLM 境界のみ)* |
| --- | --- | --- | --- | --- |
| **Dialogue / Work 組込** | `builtin.memory`, `builtin.skill`, `builtin.progress` 等 | *(承認なし)* | — | `memory`, `skill`, `progress` 等 *(短い名前を維持)* |
| **Host Workspace** | `workspace.read`, `workspace.edit`, `workspace.shell` 等 | `node/host/workspace/<hash>` | `workspace.read` 等 | `workspace__read` 等 |
| **手動 MCP** | `mcp.<conn_id>.<tool>` | `node/host/mcp/<conn_id>` | `<tool>` | `mcp__<conn_id>__<tool>` *(64文字超は末尾ハッシュ)* |
| **ホストプラグイン MCP** | `plugin.<plugin_id>.<server>.<tool>` | `node/host/plugin/<plugin_id>/<server>` | `<tool>` | `plugin__<plugin_id>__<server>__<tool>` *(同上)* |
| **端末 Workspace** | `node.<node_id>.workspace.read` 等 | `node/device:<id>/workspace/<hash>` | `workspace.read` 等 | `<node_id>__workspace__read` 等 |
| **端末固有ツール・空間操作** | `node.<node_id>.desktop.input`, `node.<node_id>.body.perch`, `node.<node_id>.sensor.temp` 等 | `node/device:<id>/builtin` | `desktop.input`, `body.perch`, `sensor.temp` 等 | `<node_id>__desktop__input` 等 *(※表情・モーション等の基本表現は Expression タグへ分離)* |
| **クライアントプラグイン**<br>*(JS / クライアント MCP)* | `node.<node_id>.plugin.<plugin_id>.<tool>` | `node/device:<id>/plugin/<plugin_id>` | `plugin.<plugin_id>.<tool>` | `<node_id>__plugin__<plugin_id>__<tool>` *(同上)* |

---

## 6. 唯一の実行パイプライン（`ToolExecutor`）と 2 フェーズ実行

`desktop.input` の `screenshot`（読み取り）vs `click`（書き込み）や、`skill` の `list`（発言権不要）vs `save`（発言権必要）のように、**実行可否やリスクが引数に依存するツール**を正しく扱うため、ツール実行を **`prepare` → 検証＆承認 → `commit_on_actor` → `finish`** のフェーズに分離します。

```rust
/// ツールがどの文脈から呼ばれたか
pub(crate) enum CallScope {
    QuickReply(Arc<DialogueTurn>), // 承認待ち不可・即時完結のみ
    Dialogue(Arc<DialogueTurn>),   // ターン有効性・グループ発言権 (claim)・unanswered 解除
    Work(Arc<WorkRun>),            // operation・touch_work・最新 frame_id 状態
    External(Operation),           // McpBridge 経由（外部ハーネスからの呼び出し）
}

pub(crate) trait Tool: Send + Sync {
    fn spec(&self) -> &ToolSpec;

    /// フェーズ1: スキーマ検証・引数正規化（revision / argv / frame_id 等）を行い、
    /// 引数依存の needs_claim や PermissionIntent（read_only / risk / subjects）を確定させる。
    async fn prepare(
        &self,
        scope: &CallScope,
        raw_args: Map<String, Value>,
    ) -> Result<PreparedCall, ToolError>;
}

pub(crate) struct PreparedCall {
    /// Dialogue のグループ会話で発言権を取る必要があるか
    pub needs_claim: bool,
    /// 正規化済みの引数（Hook への読み取り専用渡し・承認バインディングに使用）
    pub normalized_args: Map<String, Value>,
    /// 承認の扱い（Direct = 内部組込 / Guarded = 承認エンジンを通す）
    pub gate: CallGate,
    /// 実行本体
    pub invocation: Box<dyn ToolInvocation>,
}

pub(crate) enum CallGate {
    Direct,
    Guarded(PermissionIntent),
}

pub(crate) trait ToolInvocation: Send {
    /// フェーズ2: 1 アクターターン内で authorization.verify() の直後に呼ばれる。
    /// receiver 不変確認（MCP/プラグイン変更なし、端末再接続なし等）と、
    /// 必要なら端末操作の送信キュー投入までをアトミックに完了させる。
    fn commit_on_actor<'a>(
        self: Box<Self>,
        actor: &'a mut Actor,
        scope: &'a CallScope,
    ) -> BoxFuture<'a, Result<Box<dyn PendingCall>, ToolError>>;
}

pub(crate) trait PendingCall: Send {
    /// フェーズ3: アクター外で非同期 I/O 完了を待ち、共通型 ToolOutput を返す。
    fn finish<'a>(
        self: Box<Self>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolOutput, ToolError>>;
}
```

### 結果型 (`ToolOutput`) とエラー分類 (`ToolError`)

すべてのツール（ホスト MCP・クライアント MCP・Workspace・画面操作・組込）で結果型とエラー分類を統一します。

```rust
pub(crate) struct ToolOutput {
    pub text: String,
    pub frame: Option<ScreenFrame>, // 画像付き戻り値の共通フォーマット
}

pub(crate) enum ToolError {
    InvalidInput(String), // スキーマ不一致・引数不正（LLM が修正して再試行可）
    Unavailable(String),  // 前提条件不足（画像非対応・端末未接続等）
    Denied(String),       // Hook 拒否・ポリシー禁止・ユーザー拒否
    Cancelled,            // ターン / ランの中断
    Uncertain(String),    // 送信後のタイムアウト / 切断（実行済みか不明→安易な再試行を抑制）
    Failed(String),       // ツール本体が明確にエラーを返した
}
```

---

## 7. 承認エンジン（Approval Engine）設計

### 7-1. Pre-Hook との関係

- **承認エンジンはホストのコア機能（Fail-closed）として実装し、Pre-Hook とは明確に分離する。**
- プラグインの `before_tool` Hook は「設定画面のルールで書けない独自禁止条件を後付けする」ための拡張点であり、**制限を強めること（`deny`、必要なら `ask`）だけが可能で、許可を緩める（`allow`）ことは絶対にできない**。
- `before_tool` には `prepare()` で正規化された `arguments` JSON を読み取り専用で渡す（引数の書き換えは不可、監査ログにも生の引数は出力しない）。

### 7-2. ツール自己申告の `PermissionIntent`

`policy.rs` の `TARGET_KEYS` 文字列当てずっぽうと、クライアント側 `window/approvals.rs` のハードコード翻訳表を廃止し、ツール自身が承認に必要な意味情報を構造化して申告します。

```rust
pub(crate) struct PermissionIntent {
    /// 受け手（例: "node/host/workspace/<hash>", "node/device:pc1/plugin/party"）
    pub receiver: String,
    /// 正規操作名（例: "workspace.edit", "create_issue", "desktop.input"）
    pub operation: String,
    /// グループ（例: FsRead, FsWrite, Exec, Network, DeviceInput, External(String)）
    pub group: PermissionGroup,
    /// リスク分類（UI の警告表示・既定ポリシー・Always 許可粒度の上限決定に使用）
    pub risk: RiskLevel, // ReadOnly | Low | Medium | High
    /// ルール pattern の照合対象リソース（キー名当てずっぽうを廃止）
    pub subjects: Vec<PermissionSubject>, // Path(PathBuf) | Command(Vec<String>) | Domain(String) | Opaque
    /// 承認カードへそのまま表示できる人間向け要約
    pub summary: PermissionSummary, // title, detail
    /// 承認に厳格バインドする正規化引数
    pub arguments: Map<String, Value>,
}
```

### 7-3. 4 ステージ評価パイプライン

```mermaid
flowchart TB
  INTENT["PermissionIntent"]

  S1["Stage 1: Pre-Tool Hook (プラグイン拡張)<br/>・deny → 即拒否（承認カードを出さない）<br/>・ask → 要確認フラグを立てて次へ<br/>※ allow で本体のルールを緩めることは不可"]

  S2["Stage 2: 機械的ルール評価 (ene-core 純粋関数)<br/>優先順: Deny &gt; Ask &gt; Allow<br/>1. 永続ルール (Deny / Ask / Allow)<br/>2. 一時許可 (ForRun / ForSession)<br/>3. リスク既定 (ReadOnly) / モード (Standard / Auto / Full)"]

  S3["Stage 3: Auto 判定器 (AutoAssessor: Decision → Fast → Dialogue)<br/>※ Mode::Auto かつ Stage 2 が「未決定」のときのみ<br/>・安全と確信 → Allow<br/>・危険 / 判断不能 / 未設定 / エラー → 必ず Stage 4 へフォールバック<br/>  （AI が止めた理由を添えて人間に確認）"]

  S4["Stage 4: ユーザー確認 (承認カード / 会話応答)<br/>・summary + risk + 3択（今回のみ / この作業中 / 常に許可）<br/>・選択に応じてホストが安全な粒度のルールを記録"]

  AUTH["Authorization 発行<br/>→ 1 アクターターン内で verify() + commit_on_actor()"]
  REJ["拒否 (ToolError::Denied)"]

  INTENT --> S1
  S1 -- "Deny" --> REJ
  S1 -- "Pass / Ask" --> S2
  S2 -- "Deny" --> REJ
  S2 -- "Allow (※HookがAskでない)" --> AUTH
  S2 -- "Ask" --> S4
  S2 -- "Assess (Mode::Auto)" --> S3
  S3 -- "安全 (Allow)" --> AUTH
  S3 -- "危険 / 不能 / 未設定 / エラー" --> S4
  S4 -- "許可" --> AUTH
  S4 -- "拒否 / キャンセル" --> REJ
```

### 7-4. ルール保存の 2 軸（寿命 × 粒度）と失効

- **寿命（スコープ）**:
  - `Once`（今回のみ：保存なし）
  - `ForRun`（この作業ランの間：メモリ保持）
  - `ForSession`（このホスト稼働中：任意・メモリ保持）
  - `Always`（永続ルール：SQLite 保存）
- **マッチ粒度（リスクに応じて上限を制限）**:
  - **L1 引数完全一致**: `receiver` + `operation` + `arguments`（`Exec` など高リスク操作の `Always` 上限）
  - **L2 対象パターン一致**: `receiver` + `operation` + `subject` パターン（パス glob やドメイン）
  - **L3 操作単位**: `receiver` + `operation`（一般的な MCP / プラグインツール）
  - **L4 グループ単位**: `receiver` + `group`（設定画面で `group:fs.write` 等をまとめて管理）
- **承認カード UX**: カード上はシンプルに **「今回のみ (`Once`)」「この作業中 (`ForRun`)」「常に許可 (`Always`：ホストがリスクに応じた安全な粒度で自動生成したルールを提示)」** の 3 択とし、細かいパターン・グループルールは設定画面で編集する。
- **自動失効**: 接続先・コマンド・プラグインのダイジェストが変わった場合、該当 `receiver` の `Allow` ルールと一時許可を自動失効させ、実行直前の `verify` でも弾く。

---

## 8. 共有クレートとクライアント対称設計・外部公開口

### 8-1. 共有クレート `ene-workspace`
- 現行のクライアント側（`schemars` によるスキーマ自動生成・画像読み取り対応・`workspace` ハッシュ束縛）をベースに、**`WorkspaceToolSet`（`read`, `write`, `edit`, `grep`, `find`, `ls`, `shell`）** を `crates/ene-workspace` へ集約。
- Host Node と Client Node がまったく同じ定義・検証・実行実装を共有する。

### 8-2. 共有クレート `ene-mcp`（仮称）

| 層 | 責務 |
| --- | --- |
| **共通クレート `ene-mcp`** | `rmcp` の Stdio / Streamable HTTP 接続、`McpSession`、`list_tools`、タイムアウト/キャンセル付き `call_tool`（未完了時は `ToolError::Uncertain`）、結果正規化（テキスト上限・画像 1568px / 512KB JPEG 変換 → `ToolOutput`）、`readOnlyHint` 抽出、環境変数/ヘッダ/スコープの共通バリデーション |
| **`ene-host` 固有** | 複数接続の `McpPool`（リビジョン管理・排他オープン・退避）、キーチェーン認証、プラグイン信頼/`trust_read_only` 判定、`McpSource` 実装 |
| **`ene-client` 固有** | OS / Display Server 条件（`when`）フィルタ、プラグイン寿命連動、`ClientPluginMcpSource` 実装 |

### 8-3. クライアント側（`ene-client`）の対称設計
現行 `apps/ene-client/src/network/operations.rs` の手書き分岐を廃止し、**Presence ロール**（`Audio` / `Approval UI` / `Body カタログ`）と **Node ロール**（**`trait DeviceToolSource` ＋ `DeviceToolRegistry`**）に責務を整理します。

- Node 側の対等なツール実装: `ComputerToolSource`（画面操作）/ `SpatialBodyToolSource`（`perch` 等の複雑引数が必要な空間操作のみ。基本の表情・モーション・演出は Presence の Expression へ分離）/ `ClientWorkspaceToolSource`（共通 `ene-workspace`）/ `ClientPluginJsSource` / `ClientPluginMcpSource`（共通 `ene-mcp`）。
- `DeviceToolRegistry` が Node のツール申告と `DeviceOperation` 実行ルーティングを一元管理する。

### 8-4. ハーネス非依存の外部公開口（`McpBridge`）
- `ToolRegistry(Scope::Bridge)` ＋ `ToolExecutor` をそのまま 1 つのインプロセス MCP サーバーとして外部プロセスへ公開できる薄いアダプタ（`McpBridge`）を用意する。
- 現行の ACP 仕様には依存させず、将来の自作プラグインハーネスや外部 ACP エージェントのどちらからでも同じ安全境界（承認＋Hook）付きで ene のツール群を利用できるようにする。

---

## 9. 実装しながら検証・見直しするポイント（仮決定メモ）

1. **`before_tool` Hook の返却値範囲**: `deny` のみに留めるか、`ask`（強制確認）も返せるようにするか。
2. **`eye.watch` の扱い**: 決定済み。端末の目 `eye.sense` とホストのツール `watch` に分けた（§10-1）。
3. **承認ルール DB スキーマ**: `Rule` の `group` / `subject` フィールド追加と設定画面 UI でのグループ表示・編集体験。
4. **OS サンドボックスとの組み合わせ**: `ene-workspace` のパス境界に加え、`shell` や MCP 子プロセス実行に対する OS レベル隔離（Job Object / `bwrap` 等）をどこまで導入するか。

---

## 10. 実装の状況（2026-12-22 時点）

段階 0 と段階 1 の中核（`refactor/stage1-approval-core`）と、残っていた特別扱いの整理（`refactor/simplify-special-cases`）を実装しました（[実装着手計画](implementation-plan.md)）。設計からの主な決定と、まだ残っているものは次のとおりです。

### 10-1. 実装したもの

- **`PermissionIntent`（§7-2）**: `crates/ene-core/src/policy.rs`。受け手・操作・正規化済み引数・`Risk`（`ReadOnly` / `Write`）・`Subject`（`Path` / `Command(argv)` / `Url`）・端末を、ツール自身が申告します。`TARGET_KEYS`・`COMMAND_KEYS` のキー名推測は削除しました。ルールの pattern は申告された対象に照合します。§7-2 の `group`・4 段階の `RiskLevel`・`summary.detail` は、今使う実装がないため入れていません（過剰な抽象化を避ける）。
- **純粋な承認規則の移動（A2）**: 保存ルールの読み込み（`Rule::saved`）、実行許可（`RunGrant`・`run_grant_applies`。カードに出すときと使うときで同じ判定）、受け手の範囲判定（`receiver_covered`）を ene-core に移しました。
- **唯一の実行経路（§5、§7-1）**: `apps/ene-host/src/approval.rs` の `guarded`。順序は「取り消しの確認 → `before_tool` → 承認 → 1 アクターターン内で `verify` と `commit` → アクター外の `finish` → `after_tool`」です。ワークスペース・MCP・端末・ACP の `harness.prompt` と `session/request_permission` がすべてこの関数を通ります。`ToolExecutor` の trait 階層ではなく、1 関数と 2 つのクロージャに留めました。
- **`before_tool` は `deny` だけ（§9-1 の決定）**: 承認より前に動き、受け手と正規化済み引数を読み取り専用で受け取ります。`allow` などほかの答えは無視します。`ask` を入れなかったのは、ルールの `Ask` で同じことが書け、フックが確認を強制できると無人実行のときに止まる経路が増えるためです。
- **許可の粒度（§7-4）**: 利用者の判断で、MCP のツールと対象を申告しない操作は「常に許可」「この作業の間は許可」ともにツール単位（L3）、`Subject::Command` を申告する呼び出しは引数完全一致（L1）で、実行許可の対象外としました。シェル系の扱いは Claude Code（`Bash(npm run test:*)` のようなコマンド単位の許可）、Codex CLI（コマンドごとの承認と sandbox）、Goose（ツールごとの許可、シェルは毎回確認が既定）と比べ、コマンドを別扱いにする点で一致させています。以前のキー名推測による引数の束縛より MCP 側は緩くなりますが、推測が外れて毎回確認が出る状態より予測しやすいと判断しました。
- **承認カード（A3・A4）**: proto の `Approval` に `title`・`subjects`・`receiver_label`・`risk`・`grant_scope` を足し、ホストが埋めます。クライアントの翻訳表は削除し、対話ターンでは「この応答の間は許可」と表示します。
- **ツールサーバーの一本化（§3 の `McpSource`）**: 手動の MCP 接続とプラグインの `mcp_servers` を、受け手 `mcp/<接続 ID>`・`plugin/<プラグイン ID>.<サーバー名>` の一つの一覧で扱い、偽の `Connection` と `starts_with("plugin.")` 分岐を削除しました。再確認はサーバーのダイジェストの比較です。秘密値は保存のたびに変わる ID で代表させ、比較のためにキーチェーンを読みません。
- **プラグインの設定と Web 検索**: MCPB 形式の `user_config` で設定と秘密値を宣言できるようにし（比較は [プラグイン拡張](plugins.md#プラグインの設定user_config)）、`ProviderKind::Search`・`web_search.rs`・専用の設定カードを削除して、Web 検索を同梱のホストプラグイン `host-plugins/web-search/`（rmcp の stdio サーバー `ene-web-search`）にしました。
- **公開機能の一覧（B1）**: 供給元ごとの見出しで分け、高さ 216px の内側スクロールをやめました。
- **ローカル推論サーバーのリース（A1）**: リースを `Endpoint` の複製の寿命ではなく実行中のリクエストに持たせ、予算に収まらない起動は断ります。Ollama の `keep_alive`（最後の要求からの時間で解放）と llama-swap の TTL（同じく最後の要求から）を比べ、ene では承認待ちで止まった作業がサーバーを抱え続けないよう「リクエストの間だけ保持し、あとはアイドル期限で解放する」形にしました。
- **ツールの表（§5）**: ホストのツールは `apps/ene-host/src/tools.rs` の `Toolset` にあり、1 つの `Tool` が定義（名前・説明・スキーマ）と実行を一緒に持ちます。以前は定義と実行が別の場所にあり、`match name`・`starts_with("device_")`・`external_N` の対応表でつないでいました。対話と作業で別々に書いていた `skill`・記憶の検索・端末の能力は 1 つの定義になり、呼び出し元の違い（ターンか作業か）は `Caller` が持ちます。`ToolRegistry`・`ToolSource`・`Tool` の trait は、実装が 1 つずつしかないため作っていません。
- **公開名（§5-2）**: `wire_name` が `mcp__<サーバー>__<ツール>`・`device__<能力>` の形にします。使えない文字は `_` に置き換え、置き換えたか 64 文字を超えたときは元の名前の SHA-256 の先頭 8 桁を末尾に付けるので、別のツールが同じ名前になりません。同じ名前の 2 つ目は登録を断ります。比べた方式は次のとおりです。

  | 方式 | 例 | 良い点 | 困る点 |
  | --- | --- | --- | --- |
  | 連番 | 以前の ene（`external_1`） | 必ず短い | モデルに意味が伝わらず、一覧が変わると同じ名前が別のツールを指す |
  | `mcp__<サーバー>__<ツール>` | Claude Code・[Codex](https://codex.danielvaughan.com/2026/04/15/mcp-tool-namespace-unification/) | 読めて、供給元が分かる | [64 文字を超えると API に断られる](https://claudeissues.com/issue/20643-mcp-tool-names-can-exceed-64-character-api-limit-causing-session-breaking-errors) |
  | 上の形＋ハッシュの末尾 | [Codex の長い名前](https://instagit.com/openai/codex/codex-mcp-server-support-implementation/) | 上限と衝突の両方を防ぐ | 末尾が読みにくい |

  MCP の仕様（[SEP-986](https://modelcontextprotocol.io/community/seps/986-specify-format-for-tool-names)）はドットも認めますが、モデルの API が受け付けないため 3 つ目を選びました。
- **作業フォルダーのツール（§8-1）**: `read`・`write`・`edit`・`grep`・`find`・`ls`・`shell` は `crates/ene-workspace/src/tools.rs` の 1 つの表にあり、ホストと端末が同じ定義・検証・実行を使います。ホストだけにあった名前付きタスク（`ENE_WORKSPACE_TASKS`）は削除しました。`shell` はどちらでもコマンドの完全一致で承認します。
- **端末の能力の申告（§9-2 の決定）**: 能力は表示名（`title`）・見出し（`source`）・既定の許可（`default_granted`）・自分から知らせる目かどうか（`sense`）を自分で申告し、ホストの名前の一覧はなくなりました。`eye.watch` は端末が知らせる目 `eye.sense` と、作業モデルが使うホストのツール `watch` に分けました。監視の条件はホストが持つ状態なので、ホストのツールにするほうが `device::dispatch` に例外を作らずに済みます。`watch` もウィンドウ名をモデルへ送り始める操作なので、受け手 `device/<端末 ID>`・操作 `watch` で `guarded` を通り、ルール・`before_tool`・監査が効きます。許可は「利用者が動かしたスイッチ」だけを保存し、既定は申告のたびに計算し直します。
- **対象と危険度の決め方**: パスの対象は `.` と空の区切りを除いた 1 つの書き方にそろえてから照合するので、`././private/x` のような書き方で拒否ルールを避けられません。コマンドを申告する呼び出しは、供給元が読み取り専用と名乗っても読み取り専用として扱いません。
- **ACP の許可要求の読み方**: 許可要求の `toolCall` は「変わった項目だけ」を運ぶ更新なので、先に届いた `tool_call` の通知に重ねてから承認します（`harness.rs` の `Progress::whole`）。以前は要求だけを見ていたため、種類（`kind`）を省いたコマンドが普通のツールとして扱われ、「常に許可」がそのツールのすべてのコマンドに効きました。通知もなく種類が分からない呼び出しは、コマンドと同じく引数の完全一致で承認します。比べた方式は次のとおりです。

  | 方式 | 例 | 良い点 | 困る点 |
  | --- | --- | --- | --- |
  | 通知に重ねて読む | [Zed](https://github.com/zed-industries/zed/blob/main/crates/acp_thread/src/acp_thread.rs) | ACP の仕様どおり。[Claude 用アダプター](https://github.com/agentclientprotocol/claude-agent-acp/blob/main/src/permissions/presentation.ts)のように種類を省く相手でも分かる | 通知のない呼び出しは「その他」になる |
  | ツール名の一覧で分類する | [OpenClaw](https://github.com/openclaw/openclaw/blob/main/src/acp/approval-classifier.ts) | 分からないものを自動で許可しない | `bash`・`shell` などの名前の一覧が要り、知らない名前を見落とす |
  | 要求に毎回すべて入れてもらう | [Gemini CLI](https://github.com/google-gemini/gemini-cli/blob/main/packages/cli/src/acp/acpSession.ts) | 受け手は何も覚えなくてよい | エージェント側の作り方なので、ene からは保証できない |

  1 つ目を選び、足りない部分には 2 つ目の「分からないものは許可を広げない」だけを取り入れました。名前の一覧は作っていません。

### 10-2. 残っているもの

- **`ene-mcp` の切り出し（C1、§8-2）**: 行っていません。ホストと端末の MCP で共通なのは rmcp の呼び出しだけで、接続の管理・認証・権限の扱いが違うため、いま切り出すとコードが増えます。
- **正規 ID（§5-2）**: 公開名とは別の ID は作っていません。承認は受け手と操作名で決まり、`before_tool` も同じ値を受け取るためです。
- **パスを指定しない検索**: `grep`・`find`・`ls` を `path` なしで呼ぶか `glob` だけで絞ると、照合できる対象がなく、ファイル名の拒否ルール（例: `*.env`）は効きません。`.env`・`.git`・秘密鍵などの保護されたファイルは、ルールとは別に常に読めません。
- **ACP の `harness.prompt`** は対象（`Subject`）を申告しません。依頼文は自由文で、照合できる対象がないためです。
- **プラグインの MCP サーバーのダイジェストは実行ファイルを含まない**: ダイジェストは `plugin.json`・設定・有効かどうかから作るため、`plugin.json` を変えずにプラグインのフォルダーのプログラムやホストの隣の実行ファイルを差し替えても、許可は残ります。実行ファイルの内容まで含めるか（起動のたびにハッシュを取る費用）、署名で確かめるかは、`ene-mcp` の切り出しと一緒に決めます。
- **MCP の受け手の再確認でプラグインの探索が走る**: 呼び出しのたびに `mcp_servers` がプラグインのフォルダーと設定の行を読みます。キーチェーンはサーバーの起動時にしか読まないので待ち時間は短くなりましたが、一覧を変更時だけ作り直す形にはまだしていません。
- §9-3（ルールの `group` 列と設定画面）と §9-4（OS サンドボックス）は未着手です。