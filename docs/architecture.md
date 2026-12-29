# 全体アーキテクチャ

> **ステータス: 未実装（目標とする設計）**　ここに書くのは ene の理想の姿で、クレート名・API・画面は現行のコードにまだ存在しないものを含みます。現在の動作はソースコードとテストを確かめてください。

この文書では ene の実行基盤、物理・論理の責務分離、マイクロカーネル構造、永続化とクレートの依存関係、採用技術の方針を示します。
最上位の設計思想と優先順位は [設計思想とシステム原則](principles.md)、共通の言葉は [用語集](terms.md)、利用者から見た機能仕様は [機能仕様の一覧](README.md#機能仕様と利用イメージ)、中核の概念モデルは [中核概念モデル](design/core-concepts.md) を参照してください。

---

## 物理と論理の分離（Host / Client × Presence / Node）

ene は物理的なプロセス配置（`Host` と `Client`）と、通信プロトコル上の論理ロール（`Presence` と `Node`）を明確に分離します。

- 物理配置では、公式バイナリ `ene-host`（`Host`）が脳・調停・状態管理・拡張基盤を担う常駐中枢としてローカル PC や VPS の 1 か所で稼働し、公式デスクトップアプリ・スマホ・Web ブラウザ・CLI・ラズパイ常駐スクリプトなどの各端末実装（`Client`）が OS や言語を問わず Host に接続します。
- 通信プロトコル上の論理ロールは 2 つに分かれます。
  - `Presence`（対面の場）：ユーザーと向き合う窓口（テキスト・音声入出力・承認 UI・`Body` 表現カタログ・表示中コンパニオン集合）です。同じコンパニオンは同時に最大 1 つの `Presence` にのみ排他常駐し、別端末から呼び出すと後勝ちでその端末へ移動します。
  - `Node`（手足とセンサー）：ファイル操作・コマンド・画面操作・ハードウェアセンサーなど、環境に対するツール実行と刺激（`Stimulus`）発生を担います。複数同時にオンラインになれ、どの `Presence` からでもホスト側の環境や接続中の別端末の `Node` を横断利用できます。

`Presence` と `Node` はどちらもプロトコル上の純粋な仕様であり、Node に独自のプラグイン基盤を押し付けません。ペアリングは物理端末（Client）ごとに 1 回だけ行い、公式デスクトップのように 1 台の端末が `Presence` とローカル `Node` 機能（画面操作子プロセスや、リモートホスト接続時のローカルワークスペース操作等）を束ねて動的に申告することも、ラズパイ等の単体機器を独立した `Node` 端末として接続することもできます（同一 PC でローカルホストを自動起動した構成では、同じマシンのワークスペースが二重公開されないようホスト側 1 つに整理します）。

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
    ATTN["統一 Stimulus & Attention 層<br/>時間経過・4優先度 / 汎用Watch / 排他Presence & キャラ間リレー"]
    CORE["Host Kernel（コンパニオンごとの常駐ループ）<br/>・連続タイムライン(messages + companion_timeline) & 背景並列 Compact<br/>・頭と手の完全分業 & 並列 WorkSession / inbox / 中断<br/>・統一ツール実行パイプライン（観測文脈付き before_tool）<br/>・インライン Expression 3分岐パーサ & QuickReply<br/>・基本4モダリティ窓口（優先度制御）"]
    DB["永続化境界<br/>正規化コアDB + プラグイン専用ストレージ"]

    subgraph HPlugins["Host プラグイン群（標準同梱 Rust + 同梱/外部常駐RPC + 宣言型MCP）"]
      P_APPR["承認 & 監査プラグイン<br/>（静的ルール → Auto判断LLM → 頭/本人）"]
      P_MEM["記憶・心・成長・SKILL.md プラグイン<br/>（並列 on_compact・Hermes型スキル管理）"]
      P_PERC["見守り・イベント選別プラグイン<br/>（advisory on_stimulus）"]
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

`ene-host` は最小のマイクロカーネルとして設計し、統一プラグイン基盤を Host の 1 か所だけに集約します。

### コアが直接所有するもの（最小核）
1. コンパニオンごとの常駐ループ：居場所・進行中のターン・待ち行列はそのコンパニオンのループだけが持ち、ほかの場所に写しを作りません。刺激・呼び出し・停止・消去はすべてループへ送り、1 つずつ処理します（[常駐ループ](design/core-concepts.md#コンパニオンごとの常駐ループ)）。コンパニオンに属さない状態は、接続中の端末とプラグインの登録だけです。プラグインの有効状態・マニフェスト・登録済みフック/ツールはメモリに単一所有し、呼び出しごとのディスク走査を行いません。
2. 統一 `Stimulus` & Attention 層と排他 `Presence` 管理：発話・テキスト・タッチ・時間経過（ハートビート／アイドル）・画面観測・センサー・予定・作業完了などあらゆる出来事を単一の型 `Stimulus` として受け取り、4 段階の優先度（`Interrupt` / `Queue` / `DropIfBusy` / `Background`）、汎用 `Watch` 購読、コンパニオンごとの単一 `Presence` 排他常駐（後勝ち移動）、複数コンパニオン同席時の一斉推論・発話権調停（0.3 秒出力バッファ）およびキャラクター間会話リレーを司ります。
3. 連続タイムライン（FTS5 検索対応）・ゼロ待ちバックグラウンド圧縮・不変の `Profile`・並列 `WorkSession` 状態管理：会話部屋で分けないマスター発言ログ（`messages`）とキャラ別タイムライン（`companion_timeline`）、過去会話全文検索（`session_search`）、コンテキスト使用率に応じた裏側での非同期スライディング要約と並列 `on_compact` フック発火、受信箱（`inbox`：不在時も完了時点で履歴保存＋再接続時の声かけ）、独立して並列実行できる `WorkSession` と中断トークンをコアが管理します。
4. 統一ツール実行パイプラインと薄い安全殻：「手（`WorkSession`）」が呼ぶ Host プラグイン由来のツールもリモート `Node` 由来のツールもすべて 1 本のパイプラインで処理し、拒否権（Veto）・有効な `critical` フックの Fail-Closed・実行対象の凍結（`FrozenCall`）＋作業の目的・発端と直前観測の読み取り文脈付与・プラグイン管理境界の分離と `on_stimulus` 改ざん禁止・回答者の区別を強制します。`before_tool` は全フックの判定を集めて最も厳しいものを採り、確認カードと再開はコアが受け持ちます。確認は `静的ルール → Auto判断LLM（DecisionModel・ポリシー設定可） → 頭/本人` の 3 段階で最小化し、`Interaction`（確認待ち）は `WorkSession` のチェックポイントと共に DB へ保存して不在・再起動をまたいで再開できます（軽量 OS サンドボックスは各ツール／`Node` 側の標準的な誤操作防止機構として備えます）。
5. 「頭」と「手」の分業・インライン `Expression` 3 分岐パーサ・任意の `QuickReply` 連結：「頭」は内部即時ツール（外部へ出ないと宣言し利用者が認めた `head_pinned` ツール＋コア操作）と非同期 `work` 委譲のみを持って対話の応答性を最優先し、外部ツールと段階的開示（`tool_search` / `tool_load`）はすべて「手（`WorkSession`）」へ隔離します。LLM 出力ストリームの `[[kind:name]]` タグ（`expr` / `motion` / `look` / `effect` の 4 種固定）は表示・TTS・Body 演出へリアルタイム分離し、任意の `QuickReply`（文途中のぶつ切り禁止）確定後に `dynamic_tail` 引き継ぎで本思考へ繋ぎます。
6. 基本 4 モダリティのモデル呼び出し機能（優先度付き）とクリーンなプラグイン ABI：コアは `Language` / `Embedding` / `Stt` / `Tts` の基本呼び出し（対話と背景処理の優先度区別付き）と既定モデルだけを持ち、特定プラグイン専用の HTTP エンドポイントや専用経路は持ちません。普段の対面画面は没入感を保ちつつ、設定・管理画面やサードパーティ UI は汎用プラグイン API（`/v1/plugins/*`）とコア API から記憶・心・スキル・作業・ポリシーを確認・編集でき、記憶や承認も外部プロセス製プラグインへ差し替え可能です。

### 標準 Host プラグインへ分離するもの
承認・監査（`ene-plugin-approval`）、記憶・心・成長・スキル（`ene-plugin-memory`）、見守り・イベント選別（`ene-plugin-perception`）、作業実行ループおよび外部 ACP ブリッジ（`ene-plugin-work`）、クラウドプロバイダー（`ene-plugin-providers`）、予定・ホスト側作業フォルダー・MCP ブリッジ（`ene-plugin-host-tools`）は組み込み Rust プラグインとして、ローカル推論ランタイム（`apps/ene-plugin-local-runtime`）は同梱の独立 sidecar（常駐 RPC）プラグインとして、サードパーティ拡張とまったく同じ `ene-plugin-abi` 仕様で実装します（[プラグイン拡張の設計](design/plugins.md)）。

---

## データ境界と永続化（Domain / Wire / DB の 3 層分離）

Wire 仕様・内部ドメイン型・永続化スキーマを明確に分離し、通信形式の変更が DB スキーマに影響する結合を排除します。

- `ene-domain`：通信にも DB にも依存しない純粋なドメイン型と不変条件（`Stimulus`、`Expression` パーサ、安全不変条件の型など）です。
- `ene-protocol`：HTTP + WebSocket の Wire DTO と JSON Schema 自動生成を担います。`TurnPhase` のような共通の列挙は `ene-domain` の型をそのまま使います。クライアントへの通知とスナップショットはカーネルがこの型で直接作り、同じ形の内部イベントを挟んで詰め替えることはしません。DB の行の型とは分けたままにします。
- `ene-store`（正規化コア SQLite DB `ene.sqlite`）：[コア DB の表](#コア-db-の表)を、正規化カラム・外部キー・エンティティ単位の楽観的ロック（`revision`）・明示マイグレーションで管理します。WAL モードと `secure_delete = ON` を有効化し、物理消去時は `PRAGMA wal_checkpoint(TRUNCATE)` まで確認します。
- プラグイン専用ストレージ：各 Host プラグインには軽量な Host 管理 KV API と、高度な索引（例：記憶プラグインの FTS5 + Vector 用 `memory.sqlite`）を持てる専用データディレクトリ（`<state>/plugins-data/<plugin_id>/`）の 2 層を提供します。`on_history_erased` / `on_companion_deleted` ライフサイクルフックで物理消去を統一保証します。保存データは会話由来と設定に分け、履歴消去では会話由来だけを消します。
- 資格情報隔離：API キー等の秘密情報は OS キーチェーン（Windows では `ene-host` の状態フォルダーに置く DPAPI 暗号化ファイル、ヘッドレス環境では所有者限定ファイル／環境変数）へ隔離し、平文設定や SQLite へ残しません。

### コア DB の表

表の名前と役割は先に決め、列はその表を使う段階で決めます。後の段階の表は、マイグレーションで足します。どの表も `STRICT` とし、時刻は API と共通の RFC 3339（UTC）文字列、設定エンティティは `revision` による楽観的ロックを持ちます。

検索・結合・外部キー・原子トランザクションが必要な領域は正規化テーブルに置き、件数が少なく丸ごと読み書きする設定系エンティティ（`clients`・`pairings`・`connections`・`connection_checks`・`model_assignments`・`plugin_states`・`watches` 等）は `revision` 楽観ロック付きの汎用 `records(kind, id, revision, body_json, updated_at)` へ集約してスキーマと保守を最小限に保ちます。

| 段階 | 表 | 役割 |
| --- | --- | --- |
| 文字の会話 | `records` | 端末・ペアリング申請・接続・疎通結果・モデル割り当て・プラグイン状態などの設定エンティティ（`kind` 別、`revision` 楽観ロック付き） |
| | `companions` | コンパニオン。`Profile`・声・アバター・居場所（端末・休み中か・世代番号）・「静かにして」の期限 |
| | `messages` | 人とコンパニオンが実際に言ったこと（マスター発言ログ） |
| | `messages_fts` | 過去の会話の全文検索（trigram） |
| | `companion_timeline` | どの子がどの発言を知っているか。`(companion_id, message_id)` の複合ユニーク |
| | `companion_summaries` | キャラ別の要約と、どの発言まで含むか |
| | `turns` | ターンの発端・状態・結果 |
| | `turn_steps` | ターンの中でモデルへ送った入力と、モデルが返した部品（推論とツール呼び出しを含む） |
| | `model_usage` | 日・用途・コンパニオン・モデルごとの使用量 |
| 記憶 | `plugin_kv` | プラグインの小さなデータ（`data_class` で会話由来と設定を区分）。記憶の中身はプラグイン専用の DB に置く |
| 作業と承認 | `work_sessions`・`work_runs` | 作業と、その途中の保存 |
| | `interactions`・`inbox` | 確認、受信箱（未読通知を含む） |

最初に要る 3 つの表の列は次のとおりです。

| 表 | 列 |
| --- | --- |
| `messages` | `seq`（通し番号）、`id`、`speaker_kind`（`user`・`companion`）、`companion_id`、`speaker_name`（記録が消えても出せるように一緒に持つ）、`turn_id`、`origin_utterance_id`、`origin_client_id`、`input`（`typed`・`voice`。利用者の発言だけ）、`text`、`attachments_json`、`interrupted`、`client_message_id`（送り直しを 1 回だけ受け取るため）、`internal_tool_json`、`created_at` |
| `turns` | `id`、`companion_id`、`cause_kind`（発端の `Stimulus` の種類）、`cause_label`（画面の見出し）、`cause_text`（モデルへ見せる文）、`utterance_id`、`client_id`、`state`、`failure_reason`、`started_at`、`ended_at` |
| `turn_steps` | `turn_id`、`position`、`kind`（`input`・`response`・`tool_result`）、`parts_json`（[共通の型](design/models.md#7-1-呼び出しと応答)の部品）、`connection_id`、`model` |

`turns` と `turn_steps` はそのコンパニオンだけの記録です。履歴 API・過去会話検索・ほかのコンパニオンには出しません（画面の見出しに使う `cause_kind` と `cause_label` を除く）。

---

## クレート構成と非循環依存グラフ

ワークスペースの依存関係は完全に非循環とし、「標準プラグインがカーネル内部への専用経路を持てないこと」および「クライアント SDK がホストに依存しないこと」をコンパイラで強制します。

```mermaid
flowchart TD
  DOMAIN["ene-domain<br/>純粋ドメイン型・Stimulus・Expressionパーサ・安全不変条件"]
  PROTO["ene-protocol<br/>Presence/Node ロール型定義・WS/HTTP DTO・JSON Schema生成"]
  PABI["ene-plugin-abi<br/>Extension / ModelProvider / WorkHarness 契約 (Trait + Schema)"]

  WORKSP["ene-workspace<br/>フォルダー限定ファイル操作ライブラリ"]
  SIDECAR["ene-sidecar<br/>子プロセス閉じ込め・ダウンロード検証・常駐RPCトランスポート"]
  STORE["ene-store<br/>SQLite正規化コアDB・プラグイン専用ストレージ・キーチェーン境界"]
  CSDK["ene-client-sdk<br/>Presence/Node 実装用の薄いRust SDK (Trait + WS/HTTP)"]

  HKERNEL["ene-host-kernel<br/>コンパニオンごとの常駐ループ・Attention層・安全パイプライン・WorkSession"]

  PA["ene-plugin-approval<br/>承認・ルール・AI判定・監査"]
  PM["ene-plugin-memory<br/>記憶・心・Growth・スキル・振り返り"]
  PPERC["ene-plugin-perception<br/>見守り・イベント選別 / マスク・頻度制御"]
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
  HKERNEL --> PROTO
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
| `ene-plugin-abi` | 全プラグイン共通の宣言と、役割ごとの 3 契約（`Extension`：フック・ツール・アクション、`ModelProvider`：モデル提供、`WorkHarness`：作業戦略） | `ene-domain` のみ |
| `ene-client-sdk` | Rust で `Presence` や `Node` を実装するための薄い Trait ＋ WS/HTTP クライアント | `ene-protocol` のみ（ホスト非依存・プラグイン基盤なし） |
| `ene-store` | 正規化 SQLite コア DB、マイグレーション、プラグイン専用ストレージ、キーチェーン境界 | `ene-domain` |
| `ene-host-kernel` | コンパニオンごとの常駐ループ、Attention 層、ツール安全パイプライン、`WorkSession`、モデル窓口、クライアントへの通知とスナップショットの作成 | `ene-domain`, `ene-protocol`, `ene-plugin-abi`, `ene-store`（HTTP / WebSocket の送受信そのものは持たない） |
| `ene-plugin-*` | 標準同梱 Host プラグイン群（承認・記憶・見守り/イベント選別・作業・クラウドプロバイダー・ホストツール） | `ene-plugin-abi` と汎用インフラ部品（`ene-workspace` / `ene-sidecar`）のみ（カーネル内部・`ene-store`・他プラグインへの依存禁止） |
| `ene-workspace` / `ene-sidecar` | フォルダー限定ファイル操作、非特権 OS 軽量サンドボックスと子プロセス閉じ込め、検証付きダウンロード、常駐 RPC 基盤 | 汎用インフラ部品 |
| `ene-platform-os` / `ene-vrm-wgpu` / `ene-audio` | OS 窓・トレイ・観測（`unsafe` 集約）、VRM 描画、OS ループバック参照 AEC 付き音声 DSP パイプライン | クライアント専用部品 |
| `apps/ene-host` | HTTP/WS サーバーと標準プラグインの薄い配線バイナリ | 配線のみ（ビジネスロジックを持たない） |
| `apps/ene-plugin-local-runtime` | ローカル推論ランタイムを提供する同梱 sidecar プラグイン（制御 `stdio` JSON-RPC ＋ データ `127.0.0.1` HTTP ストリーミング） | `ene-plugin-abi`, `ene-sidecar`（ホスト本体に静的結合せず独立実行） |
| `apps/ene-desktop` | 公式デスクトップ Client（GPUI Presence ＋ ワークスペース・画面操作子プロセス等のローカル Node 束ね ＋ デスクトップ固有演出） | Client 実装の 1 つ |
| `apps/ene-node-computer-use` | 画面操作ヘルパー／Node（公式デスクトップの子プロセスとして束ねて起動でき、別端末での単独 Node 起動も可） | `ene-client-sdk`, `ene-sidecar` |

---

## 作り替えの進め方と範囲

新しいクレートは現行版の横に作り、機能がそろってから乗り換えます。通信・DB・プラグインの契約が同時に変わるため、少しずつ置き換える途中の混在形は作りません。

- 着手するときに、現行の `ene-host`・`ene-client`・`ene-core`・`ene-rpc` を `legacy/` へ移し、新しい `apps/ene-host` の名前を空けます。`ene-vrm-wgpu`・`ene-platform-os`・`ene-workspace`・`ene-sidecar`・`host-plugins/web-search` は今の場所に残し、新旧の両方から使います。
- 乗り換えるまで、両方のビルドとテストを CI で通します。現行版は凍結し、開発者自身が困る不具合だけを直します。
- 通信と DB の形は、最初から複数の端末と複数のコンパニオンを前提に作ります。

| 段階 | 範囲 |
| --- | --- |
| 最初の到達点 | デスクトップ 1 台・コンパニオン 1 体・ローカルホスト。文字の会話 → 記憶 → 作業と承認 → 音声 → アバターの順に作る |
| 乗り換えの条件 | 最初の到達点に加えて、複数のコンパニオン、離れたホスト、MCP（[ログイン](design/plugins.md#5-7-外部サービスへのログインリモート-mcp-の-oauth)を含む）、予定、画面操作、Web 検索、見守り |
| 乗り換えの後 | コンパニオン同士の掛け合い、ACP、端末の JavaScript プラグイン、外部プラグインの公開、公式の Web 版、同じ LAN の機器の直結、Opus |

### 既存データの扱い

以前のバージョンの状態ディレクトリは読み込まず、移行もしません。新しい空の状態ディレクトリで始め、以前のものはバックアップとして残します。

---

## 対応する OS

| OS | ホスト | 公式デスクトップ |
| --- | --- | --- |
| Windows | 対応 | 対応 |
| Linux（Wayland） | 対応 | 対応 |
| Linux（X11） | 対応 | 会話と画面操作だけ。アバターは表示しない。いま動いている部品を残せるあいだ続ける |
| macOS | 未対応 | 未対応 |

macOS は使う人が少ないからではなく、実機での確認と署名・公証の手間があるため、後で足す候補にとどめます。各文書にある macOS の記述は、足すときのための控えです。

---

## 公開とライセンス

- コードは `MIT OR Apache-2.0` で公開します。使う人がどちらかを選べます。
- 同梱キャラクターの姿（`ENE.vrm`）は開発者の自作で、コードのライセンスには含めません。モーションとあわせて、利用条件を `assets/` に別に書きます。
- 1.0 までは、版をまたぐ互換を約束しません。[通信](api.md#版の合わない接続)と[プラグイン](design/plugins.md#契約の版と表示する文言)のどちらも契約の版を持ち、合わなければ理由と対応する版を示して断ります。

---

## 採用技術の方針

| 領域 | 主な採用技術 | 役割と選定理由 |
| --- | --- | --- |
| 実行基盤 | `Rust`、`Tokio` | コンパニオンごとの常駐ループと、キャンセル可能な非同期 I/O を分離する |
| ホスト ⇔ クライアント通信 | `HTTP/1.1 & HTTP/2` + `WebSocket`（`JSON` + `JSON Schema` 自動生成 + `Binary` PCM/Opus フレーム） | ブラウザ・スマホ・デスクトップ・ラズパイ・任意言語から標準機能だけで接続でき、ローカル低遅延 PCM とモバイル向け Opus 圧縮を両立する（[ホスト API](api.md)） |
| 永続化 | 組み込み `SQLite`（WAL・`secure_delete`・FTS5 trigram） | 正規化コア DB（過去会話全文検索含む）とプラグイン専用ストレージを外部デーモン不要で扱う |
| 秘密情報保護 | OS キーチェーン／Windows の保護フォルダー（DPAPI）／ヘッドレス向け保護格納先 | 資格情報を平文設定や SQLite から隔離する |
| 拡張・子プロセス・サンドボックス | `ene-plugin-abi`（組み込み Rust ＋ 常駐 JSON-RPC 2.0 制御 ＋ ローカル HTTP ストリーミング）、OS 非特権サンドボックス（Windows 低い整合性レベル + Job Object、Linux `bubblewrap` / Landlock、macOS `sandbox-exec`） | 普段の作業を止めずに作業外フォルダーへの誤書き込みを防ぎ、子プロセスの確実な回収を保証する（秘密情報パスを読ませない範囲は OS で変わる） |
| 公式デスクトップ UI・音・3D | `GPUI`（`gpui::component`）、`cpal`・`sonora`（OS 再生ループバック参照 AEC）・`earshot`・ONNX Runtime（Smart Turn）、`ene-vrm-wgpu` | 透過アバター表示、PC 再生音を除去した端末内発話切り出し、単一テーマの UI を実現する |

詳細は [中核概念モデル](design/core-concepts.md)、[ホスト API](api.md)、[プラグイン拡張の設計](design/plugins.md)、[心と記憶](design/mind.md)、[作業実行の設計](design/work.md)、[クライアント設計](design/client.md)、[モデルとプロバイダー](design/models.md) を参照してください。
