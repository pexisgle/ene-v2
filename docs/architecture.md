# 全体アーキテクチャ

> **ステータス: 目標とする設計（一部だけ実装済み）**　ここに書くのは ene の理想の姿で、クレート名・API・画面は現行のコードにまだ存在しないものを含みます。現在の動作はソースコードとテストを確かめてください。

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

  subgraph Host["公式 ene-host（唯一のマイクロカーネル & 単一 remoc プラグイン基盤）"]
    NET["Transport 境界<br/>Control WS / Voice WS / HTTP OpenAPI"]
    ATTN["統一 Stimulus & Attention 層<br/>時間経過・4優先度 / 汎用Watch / 排他Presence & 事前ルーティング+リレー"]
    CORE["Host Kernel（コンパニオンごとの常駐ループ）<br/>・連続タイムライン(messages + companion_timeline) & 背景並列 Compact<br/>・頭と手の完全分業 & 並列 WorkSession / inbox / 中断<br/>・統一ツール実行パイプライン（会話+観測文脈付き before_tool 判定集約）<br/>・インライン Expression 3分岐パーサ<br/>・基本4モダリティ窓口（rig-core ネイティブ型・優先度制御）"]
    DB["永続化境界（単一 rusqlite: 1 Writer + N Readers）<br/>正規化コア表 + プラグイン名前空間 KV / 日本語 FTS5 & Vector 索引"]

    subgraph HPlugins["Host プラグイン群（remoc 統一契約：組み込みインメモリ / 外部 Rust 子プロセス）"]
      P_APPR["承認 & 監査プラグイン<br/>（静的ルール → 会話文脈付きAuto判断LLM → 頭/本人）"]
      P_MEM["記憶・心・成長・SKILL.md プラグイン<br/>（並列 on_compact・Hermes型スキル管理）"]
      P_PERC["見守り・イベント選別プラグイン<br/>（advisory on_stimulus）"]
      P_WORK["Work 戦略プラグイン（標準ループ / 固定メタツール / ACP等）"]
      P_MOD["クラウドプロバイダープラグイン (rig-core)<br/>+ ローカル推論プラグイン（llama-server 等の直接子プロセス管理）"]
      P_EXT["スケジュール / Host Workspace / 外部 MCP ブリッジ (rmcp)"]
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
1. コンパニオンごとの常駐ループと共有状態：居場所・進行中のターン・接続中端末・ラウンドロビン状態などの参照用スナップショットは同期的な `CoreState` に一本化し、各コンパニオンの常駐ループはターンの直列実行・割り込み・消去待ちと `inbox` の処理に専念します（[常駐ループ](design/core-concepts.md#コンパニオンごとの常駐ループ)）。プラグインの有効状態・マニフェスト・登録済みフック/ツールはメモリに単一所有し、呼び出しごとのディスク走査を行いません。
2. 統一 `Stimulus` & Attention 層と排他 `Presence` 管理：発話・テキスト・タッチ・時間経過（ハートビート／アイドル）・画面観測・センサー・予定・作業完了などあらゆる出来事を単一の型 `Stimulus` として受け取り、4 段階の優先度（`Interrupt` / `Queue` / `DropIfBusy` / `Background`）、汎用 `Watch` 購読、コンパニオンごとの単一 `Presence` 排他常駐（後勝ち移動）、複数コンパニオン同席時の事前発話者ルーティングおよびキャラクター間会話リレーを司ります。
3. 連続タイムライン（日本語 FTS5 検索対応）・ゼロ待ちバックグラウンド圧縮・不変の `Profile`・並列 `WorkSession` 状態管理：会話部屋で分けないマスター発言ログ（`messages`）とキャラ別タイムライン（`companion_timeline`）、1〜2 文字の日本語も索引検索できる過去会話全文検索（`session_search`）、コンテキスト使用率に応じた裏側での非同期スライディング要約と並列 `on_compact` フック発火、受信箱（`inbox`：不在時も完了時点で履歴保存＋再接続時の重複しない声かけ）、独立して並列実行できる `WorkSession` と中断トークンをコアが管理します。
4. 統一ツール実行パイプラインと薄い安全殻：「手（`WorkSession`）」が呼ぶ Host プラグイン由来のツールもリモート `Node` 由来のツール（`rmcp` MCP 互換スキーマ）もすべて 1 本のパイプラインで処理し、拒否権（Veto）・有効な `critical` フックの Fail-Closed・実行対象の凍結（`FrozenCall`）＋作業の目的・発端・直前観測・直近会話履歴の読み取り文脈付与・プラグイン管理境界の分離と `on_stimulus` 改ざん禁止・回答者の区別（および `companion → user` 昇格）を強制します。`before_tool` は全フックの判定（`Allow` / `Ask` / `Deny`）を集めて最も厳しいものを採り、確認カード・保存・再開はコアが受け持ちます。確認は `静的ルール → Auto判断LLM（DecisionModel・ポリシー設定可） → 頭/本人` の 3 段階で最小化し、`Interaction`（確認待ち）は `WorkSession` のチェックポイントと共に DB へ保存して不在・再起動をまたいで再開できます（軽量 OS サンドボックスは `~/ene` 専用作業フォルダーに対する誤操作防止機構として備えます）。
5. 「頭」と「手」の分業・インライン `Expression` 3 分岐パーサ：「頭」は内部即時ツール（外部へ出ないと宣言し利用者が認めた `head_pinned` ツール＋コア操作）と非同期 `work` 委譲のみを持って対話の応答性を最優先し、外部ツールと固定メタツールによる段階的開示（`tool_search` / `tool_load` / `tool_call`）はすべて「手（`WorkSession`）」へ隔離します。LLM 出力ストリームの `[[kind:name]]` タグ（`expr` / `motion` / `look` / `effect` の 4 種、および無言 `[[silent]]`）は表示・TTS・Body 演出へリアルタイム分離します。
6. 基本 4 モダリティのモデル呼び出し機能（`rig-core` ネイティブ型・優先度付き）と犠牲ゼロのプラグイン ABI：コアは `Language` / `Embedding` / `Stt` / `Tts` の基本呼び出し（`rig-core` の推論署名リプレイと `BlobStore` 画像参照を直接連携）と既定モデルを持ち、`HostContext` を通じて単一 `rusqlite` 上の名前空間付き KV と日本語ハイブリッド検索索引を各プラグインへ提供します。標準管理リソース（記憶・心・スキル・予定・監査）は有効なプラグインへディスパッチされる型付き OpenAPI ルートとして公開し、On/Off 切り替え・差し替えと型安全性を両立します。

### 標準 Host プラグインと外部 Rust プラグイン
承認・監査（`ene-plugin-approval`）、記憶・心・成長・スキル（`ene-plugin-memory`）、見守り・イベント選別（`ene-plugin-perception`）、作業実行ループおよび外部 ACP ブリッジ（`ene-plugin-work`）、クラウド・互換プロバイダー（`ene-plugin-providers`）、ローカル推論ランタイム（`ene-plugin-local-runtime`、Cargo feature で選択可）、予定・ホスト側作業フォルダー・外部 MCP ブリッジ（`ene-plugin-host-tools`）はそれぞれ独立した Rust クレートとして `HostPlugin` を実装します。さらにホスト本体を再コンパイルせずに後から追加する外部 Rust プラグインも、組み込みとまったく同じ **`remoc` による単一の型付き双方向 RPC 契約**（組み込みは同一プロセス内のローカル直結、外部は Named Pipe / Unix Domain Socket の専用 IPC 子プロセス・CBOR エンコード）で接続します。非 Rust の外部 MCP サーバー（`rmcp`）や外部 ACP エージェント、OpenAI 互換推論サーバーは各標準プラグインの接続機能として扱い、カーネルに第 2 のプラグイン形式は持ちません（[プラグイン拡張の設計](design/plugins.md)）。

---

## データ境界と永続化（Domain / Wire / 単一 `rusqlite` DB の 3 層分離）

Wire 仕様・内部ドメイン型・永続化スキーマを明確に分離し、通信形式の変更が DB スキーマに影響する結合を排除します。

- `ene-domain`：通信にも DB にも依存しない純粋なドメイン型と不変条件（`Stimulus`、`Expression` パーサ、安全不変条件の型など）です。
- `ene-protocol`：HTTP/OpenAPI + WebSocket の Wire DTO（`Node` ツール契約は `rmcp` MCP 互換）を担います。`TurnPhase` のような共通の列挙は `ene-domain` の型をそのまま使います。クライアントへの通知とスナップショットはカーネルがこの型で直接作り、同じ形の内部イベントを挟んで詰め替えることはしません。DB の行の型とは分けたままにします。
- `ene-store`（単一 `rusqlite` コア DB `ene.sqlite` ＋ 統一設定ストア `config.json`）：
  - コア DB（`ene.sqlite`）は **1 Writer（`BEGIN IMMEDIATE` 直列書き込み）＋ N Readers（並列読み取りプール）** 構成で [コア DB の表](#コア-db-の表)を管理し、SQLite WAL 本来の並列読み取り性能とデッドロック防止を両立します。`secure_delete = ON` を有効化し、物理消去時は全文検索の索引の作り直し（FTS5 の `optimize`）と `PRAGMA wal_checkpoint(TRUNCATE)` まで確認します。また SQLite Online Backup API（ファイル DB では独立した読み取り専用接続）による、書き込みを止めないホスト無停止バックアップを提供します。
  - 人間が閲覧・編集するホスト設定（`AppConfig`：`server` 起動設定・`host` 運用設定・`connections`・`model_assignments`・`plugins` の有効/無効と設定値）は `config.json`（既定 `<state>/config.json`、`--config` / `ENE_CONFIG` で変更可）に集約し、`apps/ene-host` で `figment` により **`Default < config.json < ENE_* 環境変数 < clap CLI 引数`** の順に階層解決します。UI（HTTP API）からの更新はエンティティ別 `revision` 楽観ロックとディスク上の SHA-256 変更検知（稼働中の外部手動編集を上書きしない保護）を通したうえでアトミックに書き戻します。
- プラグインストレージと短命 Blob：各プラグインには `HostContext` を通じて、プラグイン ID と `data_class`（`conversation` / `settings`）で隔離された **名前空間付き KV（`plugin_kv`）** と **名前空間付きハイブリッド検索索引（`plugin_index`：列分離 `unigrams` / `bigrams` の日本語 FTS5 ＋ メモリキャッシュ付き Vector）**、およびファイル配置用の専用ディレクトリ（`<state>/plugins-data/<plugin_id>/`：`SKILL.md` やローカル推論エンジン・GGUF 用）を提供します。また短命 `BlobStore` は `<state>/blobs/` に永続化し、再起動時の復元と期限切れ／追い出し時のファイル削除を行います。これにより、記憶プラグインが別 SQLite DB を重複管理する必要がなくなり、履歴全消去（`POST /v1/history/erase`）がコア履歴と全プラグイン（無効中を含む）をまたいで **1 つの SQLite トランザクションで 100% 原子的に完了**します。
- 資格情報隔離：API キー等の秘密情報（プラグインの `SettingType::Secret` を含む）は OS キーチェーン（現時点の Windows 実装は `ene-store` を `#![forbid(unsafe_code)]` に保つため `keyring-core` / 所有者限定ファイルを使用し、将来的には Low-IL プロセスからの読み取りを防ぐため `S:(ML;OICI;NRNW;;;ME)` で保護した `ene-host` 状態フォルダー内の DPAPI 暗号化ファイルへ移行予定。ヘッドレス環境では所有者限定ファイル／環境変数）へ隔離し、平文設定や SQLite へ残しません。

### コア DB の表

表の名前と役割は先に決め、列はその表を使う段階で決めます。後の段階の表は、マイグレーションで足します。どの表も `STRICT` とし、時刻は API と共通の RFC 3339（UTC）文字列（定期予定や静音時間帯の現地時刻計算用にホスト設定 `config.json` の `host.timezone` として IANA `timezone` を保持）、設定エンティティは `revision` による楽観的ロックを持ちます。

検索・結合・外部キー・原子トランザクションが必要な領域は正規化テーブルに置き、件数が少なく丸ごと読み書きする内部状態エンティティ（`connection_check`・`compact_cursor`・`plugin_runtime_meta` 等）は `revision` 楽観ロック付きの汎用 `records(kind, id, revision, body_json, updated_at)` へ集約します。ペアリング済み端末（`clients`）はトークン照合と Node 有効フラグの原子更新のため正規化テーブルとして分離します。

| 段階 | 表 | 役割 |
| --- | --- | --- |
| 文字の会話 | `records` | 疎通結果（`connection_check`）・要約カーソル（`compact_cursor`）・プラグイン実行時メタデータ（`plugin_runtime_meta`：`critical_hooks` / `met_tools` 等）などの内部状態エンティティ（`kind` 別、`revision` 楽観ロック付き） |
| | `clients` | ペアリング済み端末（`client_id` PK、`token_sha256` UNIQUE、`label`、`roles_json`、`node_enabled`、`node_revision`、`revision`、`paired_at`、`updated_at`） |
| | `companions` | コンパニオン。`Profile`・声・アバター・居場所（端末・休み中か・世代番号）・「静かにして」の期限 |
| | `messages` | 人とコンパニオンが実際に言ったこと（マスター発言ログ） |
| | `messages_fts` | 過去の会話の全文検索（列分離 `unigrams` / `bigrams` で 1〜2 文字の日本語検索とフレーズ一致を行う FTS5） |
| | `companion_timeline` | どの子がどの発言を知っているか。`(companion_id, message_id)` の複合ユニーク |
| | `companion_summaries` | キャラ別の要約と、どの発言まで含むか |
| | `turns` | ターンの発端・状態・結果 |
| | `turn_steps` | ターンの中でモデルへ送った安定入力と、モデルが返した `rig-core` 応答部品（推論署名とツール呼び出しを含む。一時的な `dynamic_tail` は焼き込まない） |
| | `model_usage` | 日・用途・コンパニオン・モデルごとの使用量 |
| 記憶・プラグイン | `plugin_kv` | プラグイン別の構造化データ（`plugin_id`, `data_class` で会話由来と設定を区分） |
| | `plugin_index` / `plugin_index_fts` | プラグイン別の列分離 `unigrams` / `bigrams` 日本語 FTS5 ＋ 埋め込みベクトル索引（記憶プラグイン等が利用。`data_class` 付きでコア履歴と同一トランザクションで物理消去可能） |
| 作業と承認 | `work_sessions`・`work_runs` | 作業と、その途中のチェックポイント保存 |
| | `interactions`・`inbox` | 確認（`companion → user` 昇格状態を含む）、受信箱（未読通知を含む） |

最初に要る 3 つの表の列は次のとおりです。

| 表 | 列 |
| --- | --- |
| `messages` | `seq`（通し番号）、`id`、`speaker_kind`（`user`・`companion`）、`companion_id`、`speaker_name`（記録が消えても出せるように一緒に持つ）、`turn_id`、`origin_utterance_id`（利用者の発言では重ならず、送り直しを 1 回にまとめる）、`origin_client_id`、`input`（`typed`・`voice`。利用者の発言だけ）、`text`、`attachments_json`、`interrupted`、`internal_tool_json`、`created_at` |
| `turns` | `id`、`companion_id`、`cause_kind`（発端の `Stimulus` の種類）、`cause_label`（画面の見出し）、`cause_text`（モデルへ見せる文）、`utterance_id`、`client_id`、`message_id`（答える発言。発言がきっかけでなければ空）、`after_seq`（どの `seq` の後に並べるか）、`local_only`、`state`、`failure_reason`、`started_at`、`ended_at` |
| `turn_steps` | `turn_id`、`position`、`kind`（`input`・`response`・`tool_result`）、`parts_json`（[共通の型](design/models.md#7-1-呼び出しと応答)の部品。画像は中身を入れず、`blob_id` の参照だけを持つ）、`connection_id`、`model` |

`turns` と `turn_steps` はそのコンパニオンだけの記録です。履歴 API・過去会話検索・ほかのコンパニオンには出しません（画面の見出しに使う `cause_kind` と `cause_label` を除く）。

---

## クレート構成と非循環依存グラフ

ワークスペースの依存関係は完全に非循環とし、「標準プラグインがカーネル内部への専用経路を持てないこと」および「クライアント SDK がホストに依存しないこと」をコンパイラで強制します。

```mermaid
flowchart TD
  DOMAIN["ene-domain<br/>純粋ドメイン型・Stimulus・Expressionパーサ・安全不変条件"]
  PROTO["ene-protocol<br/>Presence/Node(rmcp互換) ロール型定義・WS/HTTP OpenAPI DTO"]
  PABI["ene-plugin-abi<br/>remoc 統一 Extension / ModelProvider / WorkHarness + HostContext 契約"]

  WORKSP["ene-workspace<br/>cap-std フォルダー限定ファイル操作ライブラリ"]
  SIDECAR["ene-sidecar<br/>子プロセス閉じ込め・軽量OSサンドボックス・検証付きダウンロード"]
  STORE["ene-store<br/>単一 rusqlite (1W+NR)・日本語 FTS5・名前空間 KV/Vector・キーチェーン境界"]
  CSDK["ene-client-sdk<br/>Presence/Node 実装用の薄いRust SDK (Trait + WS/HTTP)"]

  HKERNEL["ene-host-kernel<br/>コンパニオンごとの常駐ループ・Attention層・安全パイプライン・WorkSession"]

  PA["ene-plugin-approval<br/>承認・ルール・AI判定・監査"]
  PM["ene-plugin-memory<br/>記憶・心・Growth・スキル・振り返り"]
  PPERC["ene-plugin-perception<br/>見守り・イベント選別 / マスク・頻度制御"]
  PW["ene-plugin-work<br/>標準Workループ + ACPブリッジ"]
  PP["ene-plugin-providers<br/>クラウド・互換APIプロバイダー (rig-core)"]
  PLOCAL["ene-plugin-local-runtime<br/>ローカル推論管理（llama-server等の直接子プロセス監視・feature選択可）"]
  PE["ene-plugin-host-tools<br/>スケジュール / Host Workspace / 外部MCPブリッジ"]

  HOSTAPP["apps/ene-host<br/>axum + tower-http + OpenAPI サーバー配線 + 標準プラグイン組込"]
  CUAHELP["apps/ene-node-computer-use<br/>画面操作ヘルパー（Desktopが子プロセス管理・単体Node起動も可）"]

  OS["ene-platform-os<br/>OS窓・トレイ・観測・ロック (unsafe隔離)"]
  VRM["ene-vrm-wgpu<br/>VRM/VRMA描画 (窓非依存)"]
  AUDIO["ene-audio<br/>cpal/sonora(ドリフト補償AEC)/rubato/earshot/SmartTurn DSP"]
  DESKAPP["apps/ene-desktop<br/>GPUI Presence + ローカルNode/MCP束ね(ene-workspace・画面操作等)"]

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
  PW --> SIDECAR
  PP --> PABI
  PLOCAL --> PABI
  PLOCAL --> SIDECAR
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
  HOSTAPP --> PLOCAL
  HOSTAPP --> PE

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
| `ene-protocol` | `Presence` / `Node`（`rmcp` MCP 互換）の型契約、Control WS / Voice WS / HTTP DTO、OpenAPI スキーマ定義 | `ene-domain`（および標準 MCP スキーマ型）のみ |
| `ene-plugin-abi` | 全プラグイン共通の宣言と、`remoc`（`#[rtc::remote]` ＋ `serde`）で統一された役割別 3 契約（`Extension`・`ModelProvider`・`WorkHarness`）および `HostContext`（`rig-core` 呼び出し・名前空間付き KV／ハイブリッド検索索引） | `ene-domain`（および `remoc` / `rig-core` / `rmcp` の共通型）のみ |
| `ene-client-sdk` | Rust で `Presence` や `Node` を実装するための薄い Trait ＋ WS/HTTP クライアント | `ene-protocol`（および `ene-domain` の純粋 ID/値型）のみ（ホスト非依存・プラグイン基盤なし） |
| `ene-store` | 単一 `rusqlite`（1 Writer + N Readers）コア DB、マイグレーション、日本語 unigram/bigram FTS5、名前空間プラグイン KV・Vector 索引、Online Backup、キーチェーン境界 | `ene-domain` |
| `ene-host-kernel` | コンパニオンごとの常駐ループ、Attention 層、ツール安全パイプライン、`WorkSession`、モデル窓口、クライアントへの通知とスナップショットの作成 | `ene-domain`, `ene-protocol`, `ene-plugin-abi`, `ene-store`（HTTP / WebSocket の送受信そのものは持たない） |
| `ene-plugin-*` | 独立クレート群としての標準 Host プラグイン（承認・記憶・見守り/イベント選別・作業+ACP・クラウドプロバイダー・ローカル推論ランタイム・ホストツール/MCPブリッジ） | `ene-plugin-abi` と汎用インフラ部品（`ene-workspace` / `ene-sidecar`）および外部標準クレートのみ（**カーネル内部・`ene-store`・他プラグインへの依存をコンパイラで禁止**） |
| `ene-workspace` / `ene-sidecar` | `cap-std` によるフォルダー限定ファイル操作、`~/ene` 限定の非特権 OS 軽量サンドボックスと子プロセス閉じ込め、検証付きダウンロード | 汎用インフラ部品 |
| `ene-platform-os` / `ene-vrm-wgpu` / `ene-audio` | OS 窓・トレイ・観測（`unsafe` 集約）、VRM 描画、クロックドリフト補償・ループバック参照 AEC 付き音声 DSP パイプライン | クライアント専用部品 |
| `apps/ene-host` | `axum` + `tower-http` + OpenAPI サーバーと標準プラグインの薄い配線バイナリ（`local-runtime` 等は Cargo feature で切替可） | 配線のみ（ビジネスロジックを持たない） |
| `apps/ene-desktop` | 公式デスクトップ Client（GPUI Presence ＋ ワークスペース・画面操作子プロセス・ローカル MCP サーバー等のローカル Node 束ね ＋ デスクトップ固有演出） | Client 実装の 1 つ |
| `apps/ene-node-computer-use` | 画面操作ヘルパー／Node（公式デスクトップの子プロセスとして束ねて起動でき、別端末での単独 Node 起動も可） | `ene-client-sdk`, `ene-sidecar` |

---

## 作り替えの進め方と範囲

新しいクレートは以前の版の横に作り、機能がそろってから以前の版を消します。通信・DB・プラグインの契約が同時に変わるため、少しずつ置き換える途中の混在形は作りません。

- 以前の版は、プラグインとインストーラーも含めて `legacy/` に移して凍結しました。ワークスペースから外したのでビルドもテストもせず、読むためだけに残します。新しいデスクトップができたら消します。
- `ene-vrm-wgpu`・`ene-platform-os`・`ene-workspace`・`ene-sidecar`・`web-search` は新しい版でも使う予定ですが、まだどこからも使っていないので `legacy/` に置いています。最初に使う変更でワークスペースに戻します。
- 通信と DB の形は、最初から複数の端末と複数のコンパニオンを前提に作ります。

| 段階 | 範囲 |
| --- | --- |
| 最初の到達点 | デスクトップ 1 台・コンパニオン 1 体・ローカルホスト。文字の会話 → 記憶 → 作業と承認 → 音声 → アバターの順に作る |
| 乗り換えの条件 | 最初の到達点に加えて、複数のコンパニオン、離れたホスト、MCP（[ログイン](design/plugins.md#5-6-外部サービスへのログインリモート-mcp-の-oauth)を含む）、予定、画面操作、Web 検索、見守り |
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
| ホスト ⇔ クライアント通信 | `axum` + `tower-http` + `aide`（または `utoipa-axum`）による `HTTP/1.1 & HTTP/2` OpenAPI + `WebSocket`（`JSON` + `Binary` PCM/Opus）、LAN 直結用 `rcgen` + `tokio-rustls` | ブラウザ・スマホ・デスクトップ・ラズパイ・任意言語から標準機能だけで接続でき、ルート定義と乖離しない OpenAPI 自動生成・ローカル低遅延 PCM・モバイル向け Opus 圧縮を両立する（[ホスト API](api.md)） |
| LLM・外部ツール・エージェント標準 | `rig-core`（推論署名リプレイ対応）、`rmcp`（MCP 公式 SDK、`Node` ツール契約も共通化）、`agent-client-protocol`（ACP 公式 SDK）、`jiff` + `croner`（IANA TZ 対応予定） | 実績ある外部クレートをそのまま内部標準として活用し、プロバイダー差異吸収・MCP/ACP 連携の自作変換コードとバグを最小化する |
| 永続化・検索 | 組み込み `rusqlite`（1 Writer `BEGIN IMMEDIATE` ＋ N Readers、WAL・`secure_delete`・Online Backup・日本語文字 unigram/bigram FTS5 ＋ メモリキャッシュ付き Vector） | 単一 SQLite 上で正規化コア表とプラグイン名前空間 KV／ハイブリッド索引を一括管理し、書き込み中も詰まらない並列読み取りと 100% 原子的な物理消去・無停止バックアップを実現する |
| 秘密情報保護 | OS キーチェーン／Windows の状態フォルダー内 DPAPI 暗号化ファイル（`ME` 整合性保護）／ヘッドレス向け所有者限定格納先 | Low-IL サンドボックスや SQLite・平文設定から資格情報を確実に隔離する |
| 拡張・子プロセス・サンドボックス | `remoc` 統一の `ene-plugin-abi`（役割別 3 契約、組み込みインメモリ／外部 Rust 子プロセス共通）、`cap-std`（フォルダー限定 I/O）、`process-wrap`、`~/ene` 限定の OS 非特権サンドボックス（Windows Low IL + Job Object、Linux `bubblewrap` / Landlock、macOS `sandbox-exec`） | 組み込みとホスト再コンパイル不要の外部プラグインを 1 系統で堅牢に統一し、既存ユーザーフォルダーの権限ラベルを汚さずに専用作業フォルダー外への誤書き込み防止と子プロセスの確実な回収を保証する |
| 公式デスクトップ UI・音・3D・GPU 検出 | `GPUI`（`gpui::component`）、`cpal`・`sonora`（AEC）・`rubato`（クロックドリフト補償リサンプル）・`earshot`・ONNX Runtime（Smart Turn）、`ene-vrm-wgpu`（`wgpu` アダプタ情報による内蔵/単体 GPU 検出も共用） | 透過アバター表示、デバイス間ドリフトやヘッドホン利用に配慮した発話切り出し、単一テーマの UI を実現する |

詳細は [中核概念モデル](design/core-concepts.md)、[ホスト API](api.md)、[プラグイン拡張の設計](design/plugins.md)、[心と記憶](design/mind.md)、[作業実行の設計](design/work.md)、[クライアント設計](design/client.md)、[モデルとプロバイダー](design/models.md) を参照してください。
