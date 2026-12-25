# 全体アーキテクチャ

> **ステータス: 未実装（目標とする設計）**　ここに書くのは ene の理想の姿で、クレート名・API・画面は現行のコードにまだ存在しないものを含みます。現在の動作はソースコードとテストを確かめてください。

この文書では ene の実行基盤、物理・論理の責務分離、マイクロカーネル構造、永続化とクレートの依存関係、採用技術の方針を示します。
共通の言葉は [用語集](terms.md)、利用者から見た機能仕様は [機能仕様の一覧](README.md#機能仕様と利用イメージ)、中核の概念モデルは [中核概念モデル](design/core-concepts.md) を参照してください。

---

## 物理と論理の分離（Host / Client × Presence / Node）

ene は **物理的なプロセス配置**（`Host` と `Client`）と、**通信プロトコル上の論理ロール**（`Presence` と `Node`）を明確に分離します。

- **物理**：
  - **`Host`（公式バイナリ `ene-host`）**：脳・調停・状態管理・拡張基盤を担う常駐中枢（ローカル PC でも VPS でも 1 か所で稼働）。
  - **`Client`（自由に変わりうる各端末・エッジ実装）**：公式デスクトップアプリ、スマホ、Web ブラウザ、CLI、ラズパイ常駐スクリプトなど、OS や言語を問わず Host に接続する実装。
- **論理（通信上の型定義・メソッド契約）**：
  - **`Presence`（対面の場）**：ユーザーと向き合う窓口（テキスト・音声入出力・承認 UI・`Body` 表現カタログ）。「今ユーザーがどこにいるか」に紐づく。
  - **`Node`（手足とセンサー）**：ファイル操作・コマンド・画面操作・ハードウェアセンサーなど、現実世界や環境に対するツール実行と刺激（`Stimulus`）発生を担う。**複数同時にオンライン**で、会話中の Presence とは独立して横断利用できる。

`Presence` と `Node` はどちらもプロトコル上の純粋な契約であり、**Node に独自のプラグイン基盤を押し付けません**。ペアリングは物理端末（Client）ごとに 1 回だけ行い、公式デスクトップのように **1 台の端末が `Presence` と複数のローカル `Node` 機能（ワークスペース操作・画面操作子プロセス等）を束ねて動的に申告**することも、ラズパイ等の単体機器を独立した `Node` 端末として接続することもできます。

```mermaid
flowchart TB
  subgraph Clients["Client 群（端末単位ペアリング・プロトコル契約のみを共有）"]
    subgraph Desktop["公式 Desktop Client（apps/ene-desktop）"]
      D_PRES["Presence ロール<br/>GPUI対話 / 音声DSP / 承認UI / VRM Body"]
      D_NODE["束ねられたローカル Node ロール<br/>・基本ワークスペース操作<br/>・画面操作ヘルパー子プロセス（任意ON時）"]
    end
    subgraph Mobile["スマホ / Web Client"]
      M_PRES["Presence ロール<br/>チャット / 音声(PCM・Opus) / 承認UI"]
    end
    subgraph Edge["エッジ / ラズパイ等（任意言語）"]
      E_NODE["Node ロール<br/>センサー(Stimulus) / 機器ツール"]
    end
  end

  subgraph Host["公式 ene-host（唯一のマイクロカーネル & 統一プラグイン基盤）"]
    NET["Transport 境界<br/>Control WS / Voice WS / HTTP API"]
    ATTN["統一 Stimulus & Attention 層<br/>4優先度 / 汎用Watch / 発話調停 & キャラ間リレー"]
    CORE["Host Kernel（型付き Command/Event 状態機械）<br/>・会話ログ(FTS5検索) & 不変 Profile & 背景並列 Compact<br/>・WorkSession / キュー / 中断<br/>・統一ツール実行パイプライン & 軽量OSサンドボックス<br/>・インライン Expression 3分岐パーサ<br/>・基本4モダリティ窓口 & Progressive Disclosure"]
    DB["永続化境界<br/>正規化コアDB + プラグイン専用ストレージ"]

    subgraph HPlugins["Host プラグイン群（標準同梱 Rust + 同梱/外部常駐RPC + 宣言型MCP）"]
      P_APPR["承認 & 監査プラグイン<br/>（Auto-First・広い許可スコープ・MCP自動分類）"]
      P_MEM["記憶・心・成長・SKILL.md プラグイン<br/>（並列 on_compact・Hermes型スキル管理）"]
      P_PERC["見守り選別プラグイン<br/>（advisory on_stimulus）"]
      P_WORK["Work 戦略プラグイン（標準ループ / skill_nudge / ACP等）"]
      P_MOD["クラウドプロバイダープラグイン<br/>+ 同梱 Sidecar: ローカル推論プラグイン（制御stdio + 推論HTTP）"]
      P_EXT["スケジュール / Host Workspace / MCPブリッジ等"]
    end
  end

  Desktop <-->|"Control WS + Voice WS + HTTP"| NET
  Mobile <-->|"Control WS (+ Voice WS) + HTTP"| NET
  Edge <-->|"Control WS"| NET

  NET <--> ATTN
  ATTN --> CORE
  CORE <--> DB
  CORE <--> HPlugins
```

---

## Host マイクロカーネルと単一プラグイン基盤

`ene-host` は最小のマイクロカーネルとして設計し、**統一プラグイン基盤を Host の 1 か所だけ**に集約します。

### コアが直接所有するもの（最小核）
1. **型付き `CoreCommand` / `CoreEvent` 状態機械**：任意クロージャによる内部状態の直接操作を禁止し、すべての状態遷移を明示的なコマンドとイベントに限定します。プラグインの有効状態・マニフェスト・登録済みフック/ツールはメモリに単一所有し、呼び出しごとのディスク走査を行いません。
2. **統一 `Stimulus` & Attention 層**：発話・テキスト・タッチ・画面観測・センサー・予定・作業完了/質問などあらゆる出来事を 1 つの入口 `Stimulus` で受け取り、4 段階の優先度（`Interrupt` / `Queue` / `DropIfBusy` / `Background`）、汎用 `Watch` 購読、複数コンパニオンのコンテキスト共有・実発話ベース発話権調停（無言の `Expression` は全員許容）および発話完了後のキャラクター間会話リレーを司ります。
3. **会話ログ（FTS5 検索対応）・ゼロ待ちバックグラウンド圧縮・不変の `Profile`・`WorkSession` 状態管理**：会話の参加者と生ログ、過去会話全文検索（`session_search`）、会話の範囲を伏せる汎用操作、コンテキスト使用率に応じた裏側での非同期スライディング要約と並列 `on_compact` フック発火、受信箱（`inbox`）、作業セッションのキューと中断トークンをコアが管理します。
4. **統一ツール実行パイプライン・薄い安全殻・軽量 OS サンドボックス**：Host プラグイン由来のツールもリモート `Node` 由来のツールもすべて 1 本のパイプラインを通り、**拒否権（Veto）・有効な `critical` フックの Fail-Closed・実行対象の凍結・プラグイン管理境界の分離と `on_stimulus` の改ざん禁止・回答者の区別**という薄い殻を強制します。`Interaction`（確認待ち）は DB に保存し、グレーゾーンは「頭」が会話文脈から代わりに答え、取り返しがつかない操作だけ利用者本人に尋ねることで、普段の利用者に承認を意識させません。公式の `shell` は `ene-sidecar` の非特権の軽量 OS サンドボックスで動き、作業フォルダー外への誤書き込みを防ぎます。
5. **インライン `Expression` 3 分岐パーサ・任意の `QuickReply` 連結・Progressive Disclosure**：LLM 出力ストリームの `[[kind:name]]` タグ（`expr` / `motion` / `look` / `effect` の 4 種固定）を表示・TTS・Body 演出へリアルタイム分離し、任意の `QuickReply` 確定後に `dynamic_tail` 引き継ぎで本思考へ繋ぎます。ツール定義は利用可能コンテキスト予算に対する比率で段階的開示（`tool_search` / `tool_load`）へ自動切替し、「頭」には発話に関連するツールヒントを最大 1〜2 件動的提示します。
6. **基本 4 モダリティのモデル呼び出し窓口とクリーンなプラグイン ABI**：コアは `Language` / `Embedding` / `Stt` / `Tts` の基本呼び出しと既定モデルだけを持ち、特定プラグイン専用の HTTP エンドポイントや裏口能力は持ちません。各プラグインの設定・データ初期化・固有アクションは汎用プラグイン API（`/v1/plugins/*`）と標準フック（`on_compact` 等）だけで完結するため、記憶や承認もサードパーティ製プラグインへ完全に差し替え可能です。

### 標準 Host プラグインへ分離するもの
承認・監査（`ene-plugin-approval`）、記憶・心・成長・スキル（`ene-plugin-memory`）、見守り選別（`ene-plugin-perception`）、作業実行ループおよび外部 ACP ブリッジ（`ene-plugin-work`）、クラウドプロバイダー（`ene-plugin-providers`）、予定・ホスト側作業フォルダー・MCP ブリッジ（`ene-plugin-host-tools`）は組み込み Rust プラグインとして、ローカル推論ランタイム（`apps/ene-plugin-local-runtime`）は同梱の独立 sidecar（常駐 RPC）プラグインとして、**サードパーティ拡張とまったく同じ `ene-plugin-abi` 契約**で実装します（[プラグイン拡張の設計](design/plugins.md)）。

---

## データ境界と永続化（Domain / Wire / DB の 3 層分離）

Wire 契約・内部ドメイン型・永続化スキーマを明確に分離し、通信形式の変更が DB を破壊する癒着を排除します。

- **`ene-domain`**：通信にも DB にも依存しない純粋なドメイン型と不変条件（`Stimulus`、`Expression` パーサ、安全不変条件の型など）。
- **`ene-protocol`**：HTTP + WebSocket の Wire DTO と JSON Schema 自動生成。境界で `ene-domain` と明示変換します。
- **`ene-store`**：
  - **正規化コア SQLite DB（`ene.sqlite`）**：`companions`, `conversations`, `conversation_participants`, `messages`, `message_concealments`, `conversation_summaries`, `work_sessions`, `work_runs`, `inbox`, `interactions`, `plugin_states`, `connections`, `model_assignments` 等を正規化カラム・外部キー・楽観的ロック（`revision`）・明示マイグレーションで管理します。WAL モードと `secure_delete = ON` を有効化し、物理消去時は `PRAGMA wal_checkpoint(TRUNCATE)` まで確認します。
  - **プラグイン専用ストレージ**：各 Host プラグインには、軽量な **Host 管理 KV API** と、高度な索引（例：記憶プラグインの FTS5 + Vector 用 `memory.sqlite`）を持てる **専用データディレクトリ（`<state>/plugins-data/<plugin_id>/`）** の 2 層を提供します。`on_erase` / `on_companion_deleted` ライフサイクルフックで物理消去を統一保証します。
  - **資格情報隔離**：API キー等の秘密情報は OS キーチェーン（Windows では `ene-host` の状態フォルダーに置く DPAPI 暗号化ファイル、ヘッドレス環境では所有者限定ファイル／環境変数）へ隔離し、平文設定や SQLite へ残しません。

---

## クレート構成と非循環依存グラフ

ワークスペースの依存関係は完全に非循環とし、**「標準プラグインがカーネル内部へ裏口を持てないこと」**および**「クライアント SDK がホストに依存しないこと」**をコンパイラで強制します。

```mermaid
flowchart TD
  DOMAIN["ene-domain<br/>純粋ドメイン型・Stimulus・Expressionパーサ・安全不変条件"]
  PROTO["ene-protocol<br/>Presence/Node ロール型定義・WS/HTTP DTO・JSON Schema生成"]
  PABI["ene-plugin-abi<br/>HostPlugin 統一契約 (Trait + Schema)"]

  WORKSP["ene-workspace<br/>フォルダー限定ファイル操作ライブラリ"]
  SIDECAR["ene-sidecar<br/>子プロセス閉じ込め・ダウンロード検証・常駐RPCトランスポート"]
  STORE["ene-store<br/>SQLite正規化コアDB・プラグイン専用ストレージ・キーチェーン境界"]
  CSDK["ene-client-sdk<br/>Presence/Node 実装用の薄いRust SDK (Trait + WS/HTTP)"]

  HKERNEL["ene-host-kernel<br/>型付きCommand/Event状態機械・Attention層・安全パイプライン・WorkSession"]

  PA["ene-plugin-approval<br/>承認・ルール・AI判定・監査"]
  PM["ene-plugin-memory<br/>記憶・心・Growth・スキル・振り返り"]
  PPERC["ene-plugin-perception<br/>見守り選別・マスク・頻度制御"]
  PW["ene-plugin-work<br/>標準Workループ (+任意ACPブリッジ)"]
  PP["ene-plugin-providers<br/>クラウド・互換APIプロバイダー"]
  PE["ene-plugin-host-tools<br/>スケジュール / Host Workspace / MCPブリッジ"]

  HOSTAPP["apps/ene-host<br/>HTTP/WSサーバー配線 + 標準プラグイン組込"]
  LOCALAPP["apps/ene-plugin-local-runtime<br/>同梱 Sidecar プラグイン（制御stdio + ローカルHTTP推論）"]
  CUAHELP["apps/ene-node-computer-use<br/>画面操作ヘルパー（Desktopが子プロセス管理・単体Node起動も可）"]

  OS["ene-platform-os<br/>OS窓・トレイ・観測・ロック (unsafe隔離)"]
  VRM["ene-vrm-wgpu<br/>VRM/VRMA描画 (窓非依存)"]
  AUDIO["ene-audio<br/>cpal/sonora(OS再生音AEC)/earshot/SmartTurn DSP"]
  DESKAPP["apps/ene-desktop<br/>GPUI Presence + ローカルNode束ね(ene-workspace・画面操作等)"]

  PROTO --> DOMAIN
  PABI --> DOMAIN
  STORE --> DOMAIN
  WORKSP --> SIDECAR
  CSDK --> PROTO

  HKERNEL --> DOMAIN
  HKERNEL --> PABI
  HKERNEL --> STORE

  PA --> PABI
  PM --> PABI
  PPERC --> PABI
  PW --> PABI
  PP --> PABI
  PE --> PABI
  PE --> WORKSP
  PE --> SIDECAR

  HOSTAPP --> HKERNEL
  HOSTAPP --> PROTO
  HOSTAPP --> SIDECAR
  HOSTAPP --> PA
  HOSTAPP --> PM
  HOSTAPP --> PPERC
  HOSTAPP --> PW
  HOSTAPP --> PP
  HOSTAPP --> PE

  LOCALAPP --> PABI
  LOCALAPP --> SIDECAR

  CUAHELP --> CSDK
  CUAHELP --> SIDECAR

  DESKAPP --> CSDK
  DESKAPP --> WORKSP
  DESKAPP --> SIDECAR
  DESKAPP --> OS
  DESKAPP --> VRM
  DESKAPP --> AUDIO
```

| クレート | 責務 | 依存上の制約 |
| --- | --- | --- |
| `ene-domain` | 純粋ドメイン型、`Stimulus`、`Expression` パーサ、5 つの安全不変条件の型 | 通信・DB・OS I/O に一切依存しない |
| `ene-protocol` | `Presence` / `Node` の型契約、Control WS / Voice WS / HTTP DTO、JSON Schema 生成 | `ene-domain` のみ |
| `ene-plugin-abi` | `HostPlugin` 統一契約（フック・ツール・モデル枠・設定・`Interaction`・ストレージ API） | `ene-domain` のみ |
| `ene-client-sdk` | Rust で `Presence` や `Node` を実装するための薄い Trait ＋ WS/HTTP クライアント | `ene-protocol` のみ（ホスト非依存・プラグイン基盤なし） |
| `ene-store` | 正規化 SQLite コア DB、マイグレーション、プラグイン専用ストレージ、キーチェーン境界 | `ene-domain` |
| `ene-host-kernel` | 型付き `CoreCommand/CoreEvent` 状態機械、Attention 層、ツール安全パイプライン、`WorkSession`、モデル窓口 | `ene-domain`, `ene-plugin-abi`, `ene-store` |
| `ene-plugin-*` | 標準同梱 Host プラグイン群（承認・記憶・見守り選別・作業・クラウドプロバイダー・ホストツール） | **`ene-plugin-abi` と汎用インフラ部品（`ene-workspace` / `ene-sidecar`）のみ**（カーネル内部・`ene-store`・他プラグインへの依存禁止） |
| `ene-workspace` / `ene-sidecar` | フォルダー限定ファイル操作、非特権 OS 軽量サンドボックスと子プロセス閉じ込め、検証付きダウンロード、常駐 RPC 基盤 | 汎用インフラ部品 |
| `ene-platform-os` / `ene-vrm-wgpu` / `ene-audio` | OS 窓・トレイ・観測（`unsafe` 集約）、VRM 描画、OS ループバック参照 AEC 付き音声 DSP パイプライン | クライアント専用部品 |
| `apps/ene-host` | HTTP/WS サーバーと標準プラグインの薄い配線バイナリ | 配線のみ（ビジネスロジックを持たない） |
| `apps/ene-plugin-local-runtime` | ローカル推論ランタイムを提供する同梱 sidecar プラグイン（制御 `stdio` JSON-RPC ＋ データ `127.0.0.1` HTTP ストリーミング） | `ene-plugin-abi`, `ene-sidecar`（ホスト本体に静的結合せず独立実行） |
| `apps/ene-desktop` | 公式デスクトップ Client（GPUI Presence ＋ ワークスペース・画面操作子プロセス等のローカル Node 束ね ＋ デスクトップ固有演出） | Client 実装の 1 つ |
| `apps/ene-node-computer-use` | 画面操作ヘルパー／Node（公式デスクトップの子プロセスとして束ねて起動でき、別端末での単独 Node 起動も可） | `ene-client-sdk`, `ene-sidecar` |

---

## 既存データの扱い

以前の版の状態ディレクトリは読み込まず、移行もしません。新しい空の状態ディレクトリで始め、以前のものはバックアップとして残します。

---

## 採用技術の方針

| 領域 | 主な採用技術 | 役割と選定理由 |
| --- | --- | --- |
| 実行基盤・状態機械 | `Rust`、`Tokio` | 型付き `Command/Event` ループとキャンセル可能な非同期 I/O を分離する |
| ホスト ⇔ クライアント通信 | `HTTP/1.1 & HTTP/2` + `WebSocket`（`JSON` + `JSON Schema` 自動生成 + `Binary` PCM/Opus フレーム） | ブラウザ・スマホ・デスクトップ・ラズパイ・任意言語から標準機能だけで接続でき、ローカル低遅延 PCM とモバイル向け Opus 圧縮を両立する（[ホスト API](api.md)） |
| 永続化 | 組み込み `SQLite`（WAL・`secure_delete`・FTS5 trigram） | 正規化コア DB（過去会話全文検索含む）とプラグイン専用ストレージを外部デーモン不要で扱う |
| 秘密情報保護 | OS キーチェーン／Windows の保護フォルダー（DPAPI）／ヘッドレス向け保護格納先 | 資格情報を平文設定や SQLite から隔離する |
| 拡張・子プロセス・サンドボックス | `ene-plugin-abi`（組み込み Rust ＋ 常駐 JSON-RPC 2.0 制御 ＋ ローカル HTTP ストリーミング）、OS 非特権サンドボックス（Windows 低い整合性レベル + Job Object、Linux `bubblewrap` / Landlock、macOS `sandbox-exec`） | 普段の作業を止めずに作業外フォルダーへの誤書き込みを防ぎ、子プロセスの確実な回収を保証する（秘密情報パスを読ませない範囲は OS で変わる） |
| 公式デスクトップ UI・音・3D | `GPUI`（`gpui::component`）、`cpal`・`sonora`（OS 再生ループバック参照 AEC）・`earshot`・ONNX Runtime（Smart Turn）、`ene-vrm-wgpu` | 透過アバター表示、PC 再生音を除去した端末内発話切り出し、単一テーマの UI を実現する |

詳細は [中核概念モデル](design/core-concepts.md)、[ホスト API](api.md)、[プラグイン拡張の設計](design/plugins.md)、[心と記憶](design/mind.md)、[作業実行の設計](design/work.md)、[クライアント設計](design/client.md)、[モデルとプロバイダー](design/models.md) を参照してください。
