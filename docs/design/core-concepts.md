# ene の根本概念アーキテクチャ（仮決定）

> **ステータス**: 仮決定（設計方針の合意メモ）。実装を進めながら細部の違和感やエッジケースが見つかった場合は、この文書を随時見直して更新します。**後方互換性は考慮しません**。

この文書は、[構想](../vision.md) と [用語集](../terms.md) の「頭・手・目・体」を土台に、システム全体の根っこにある **5 つの根本概念モデル** をまとめたものです。

- 関連文書: [モデルプロバイダの抽象化設計](provider-abstraction.md)・[ツール・Node・承認エンジンの抽象化設計](tool-and-approval-abstraction.md)・[エージェントループ・Work Harness の抽象化設計](harness-abstraction.md)・[心・記憶・会話圧縮の設計](mind.md)

---

## 全体マップ：「頭・手・目・体」×「Presence・Node」×「記憶・成長」

```mermaid
flowchart TB
  subgraph ClientSide["接続先（1端末が Presence / Node の片方または両方を提供）"]
    PRES["Presence（対面の場）<br/>・テキスト送受信（共通）<br/>・Audio（音声入出力 / 読み上げ ON/OFF）<br/>・Approval UI（承認カード可否）<br/>・Body カタログ（表情・モーション・演出）"]
    NODE["Node（作業・機器の実行環境：複数同時オンライン）<br/>・Host Node / PC / スマホ / センサー / 特殊表示等<br/>・各 Node が固有のツール群を登録"]
  end

  subgraph Host["ene-host"]
    EYE["③ 目（Perception & Attention 層）<br/>・全 Stimulus の唯一の入口<br/>・Watch 購読 / 環境状態 AmbientState<br/>・優先度＆2段階選別 (Decision → Fast → Dialogue)"]
    HEAD["頭（DialogueEngine）<br/>・Quick Reply（1ストリーム即応）＋ Head<br/>・② 統一パーサで「表示 / TTS / Body演出」へ3分岐"]
    HAND["手（WorkManager / WorkHarness）<br/>・Node 非固定で複数 Node を自由に横断<br/>・Progressive Disclosure でツール展開<br/>・ToolExecutor ＋ 4ステージ承認エンジン"]
    MEM["④ 記憶・心・スキル・成長ストア<br/>・3層性格: Profile(不変) / Growth(長期熟成) / Mind(今の気分)<br/>・3スコープ: Companion / Shared / Context(Workspace/Node)<br/>・Memory ＋ SkillRegistry (学習済み＋プラグイン同梱)"]
  end

  PRES -- "発話 / タッチ / 見守り (Stimulus)" --> EYE
  NODE -- "センサー発火 / 外部通知 (Stimulus)" --> EYE
  HAND -- "進捗 / 完了 / 質問 (Stimulus)" --> EYE
  EYE --> HEAD
  HEAD -- "テキスト / 音声 / 同期 Body 演出" --> PRES
  HEAD -- "作業依頼" --> HAND
  HAND -- "ツール実行（承認経由）" --> NODE
  HEAD <--> MEM
  HAND -- "参照 & 完了後の Work Reflection" --> MEM
```

---

## ① `Presence`（対面の場）と `Node`（作業場）の 2 ロール分離

クライアントという 1 枚岩の概念を、役割の異なる **2 つの独立したロール** に分離します。1 つの端末／ホストはどちらか片方、または両方を提供して接続します。

### 1-1. `Presence`（対面の場：ユーザーと向き合う窓口）

ホストが事前に知る必要がある能力を、本当に振る舞いが変わる **最小の 3 項目** に絞ります（テキストの送受信は共通の土台とし、`stream` 描画するか確定後に描画するかはクライアント側の判断に委ね、Markdown 制約も Audio 読み上げ ON 時の `SpeechGuide` に吸収します）。

| 申告項目 | 意味とホスト側の適応 |
| --- | --- |
| **1. `Audio`** | 音声入力・音声出力（読み上げ ON/OFF）・割り込み可否。読み上げ ON のときだけ TTS（`SpeechStream`）と `SpeechGuide` を適用する。複数 Presence 接続時も、音声出力の床はアクティブな 1 つの Presence に絞る。 |
| **2. `Approval UI`** | 承認カードを表示できるか。不可（音声専用端末など）なら「頭」が会話で尋ねて応答を受け取る。承認カードは対応する接続中 Presence へ同期する。 |
| **3. `Body` カタログ** | この端末が表現できる表情・モーション・視線・演出プリセットの一覧（クライアントプラグインの演出も含む）。`Body` がなければ LLM へ身体表現の指示を出さない。裏側が VRM か Live2D か 2D 立ち絵かをホストは知らない。 |

- ※ 見守り（Perception）の事前登録は不要。有効な端末から ③ の統一 `Stimulus` として送られてくるだけでよい。
- ※ 作業として外部チャット（Slack / Discord 等）へ投稿・参照する機能は Presence ではなく Host の MCP Tool とする。

### 1-2. `Node`（作業・機器の実行環境）

- **複数同時オンライン・異種 Node 前提**: Host Node（常駐）・Windows/Linux PC・スマホ・ファイル I/O を持たないセンサー専用 Node（ラズパイ等）・特殊表示 Node（電子ペーパー等）をすべて対等な `Node` として扱う。
- **作業セッション（`WorkSession`）は特定 Node に縛らない**: 1 つの作業の中で「Node A で計測 → Node B のファイルへ保存 → Node C に表示」のように複数 Node を自由に横断・データ受け渡しできる。
- **内部＝外部の完全 1 対 1**: 内部でも LLM への見せ方でも「各 Node が固有のツールを持つ」（例: `raspi__sensor__temp`, `home_pc__workspace__write`, `eink__display__show_text`）。共通ツールへの無理な統合は行わない。
- **Progressive Disclosure（段階的開示）によるスケール**:
  - ツール総数が少ないとき（例: PC 1 台のみ等）は全 Node のツールをそのままフル JSON Schema で展開（遅延なし）。
  - ツール総数が閾値を超えたときは、初期状態ではコアツール（`tool_search` / `node_load` 等）＋全オンライン Node の軽量カタログ（Node 名・1 行概要）だけを渡し、作業のどのタイミングでも必要な Node / ツールをオンデマンドでフル展開する。

---

## ② `Tool`（行為・道具）と `Expression`（身体表現・演出）の分離

| 概念 | 役割 | 特徴 |
| --- | --- | --- |
| **`Tool`（行為・道具）** | 外の世界を調べる／変える | 実行結果を受け取って次の思考に使う。承認境界・Hook の対象。複雑な引数や結果確認が必要な空間操作（例: 特定ウィンドウへ移動する `perch`）もここ。 |
| **`Expression`（表現・演出）** | 発話や反応と一体になって表出する | 表情・モーション・視線・プラグイン演出プリセットなど、名前や簡単な値で出せるもの。結果待ち不要・承認不要。 |

### インライン表現タグによる 3 本ストリーム同期

```mermaid
flowchart LR
  LLM["LLM 出力ストリーム<br/>例: [[expr:surprised]]えっ、本当！？[[motion:wave]]すごいね、[[expr:happy]][laughs]おめでとう！"]
  PARSE["統一ストリームパーサ<br/>（タグ途中で切らずにリアルタイム分離）"]

  O1["① 表示・履歴・記憶（全タグ除去）<br/>「えっ、本当！？すごいね、おめでとう！」"]
  O2["② TTS / SpeechStream（Bodyタグのみ除去）<br/>「えっ、本当！？すごいね、[laughs]おめでとう！」"]
  O3["③ Body 演出イベント（Presence へ配信）<br/>音声再生タイミングに同期して順次発火"]

  LLM --> PARSE
  PARSE --> O1
  PARSE --> O2
  PARSE --> O3
```

- **構文の非衝突**: Body 表現には TTS 声タグ（`<happy>`, `[laughs]` 等の `SpeechGuide`）と衝突しない専用構文（例: `[[expr:happy]]`, `[[motion:wave]]`, `[[look:user]]`, `[[effect:celebrate]]`）を使う。未知のタグ名や閉じ忘れは安全に無視・除去し、発話や描画を絶対に止めない。
- **音声再生との同期**: 音声ありのときは音声チャンク／文の再生開始タイミングに Body 演出を紐づけて発火し、音声なしのときはテキスト表示に合わせて即発火する。
- **無言反応と Quick Reply の簡素化**: 本文が空でタグだけ出力すれば「黙って頷く・驚く」も表現でき、Quick Reply も相槌＋表情・仕草だけならツール呼び出しなしの 1 ストリームで完結する。

---

## ③ 目（Perception & Attention 層）：全 `Stimulus` の感覚・注意層

元来の「目（Perception）」を画面見守り専用から拡張し、**あらゆる外界・内部からの出来事（`Stimulus`）を受け取り、環境状態を保ち、注意を選別して「頭」へ届ける唯一の入口** に統合します。

```mermaid
flowchart TB
  subgraph Sources["刺激の供給元（すべて Stimulus を発行）"]
    direction LR
    S1["Presence<br/>発話 / テキスト / タッチ / 画面・ウィンドウ"]
    S2["Node / プラグイン<br/>センサー発火 / 外部通知"]
    S3["Host 内部・手 (Work)<br/>スケジュール / 作業進捗・完了・質問"]
  end

  subgraph Eye["目（Perception & Attention 層）"]
    WATCH["Watch（統一イベント購読管理）<br/>※今のツール watch と端末の目 eye.sense を一般化。Presence / Node へ監視条件を登録・解除"]
    NORM["1. プライバシー / Hook フィルタ（旧 mask_perception を一般化）<br/>2. 重複除外・クールダウン（旧 digest / TOUCH_QUIET を統合）<br/>3. 環境状態 AmbientState を静かに更新（旧 observations を一般化）"]
    ROUTE["4. 優先度＆宛先調停<br/>・urgency: Interrupt / Queue / DropIfBusy / Background<br/>・target: Watch登録者 / 特定コンパニオン / Active全員(グループ調停)"]
    JUDGE["5. 軽量選別（Ambient 刺激のみ・判定器: Decision → Fast → Dialogue）<br/>話しかける価値があるか判定 → NONE なら環境状態だけ保持して終了"]
    WATCH -.-> Sources
    NORM --> ROUTE --> JUDGE
  end

  HEAD["頭（DialogueEngine）<br/>喋る / 無言の Expression / 黙る (Silent) / 手へ依頼"]

  Sources --> NORM
  ROUTE -- "Direct / Work / Queue" --> HEAD
  JUDGE -- "選別通過" --> HEAD
```

### `urgency` の 4 分類

| `urgency` | 振る舞い | 具体例 |
| --- | --- | --- |
| **`Interrupt`** | 進行中の発話・思考を止めて最優先で応答 | ユーザーの直接の発話・テキスト入力 |
| **`Queue`** | 今の会話が終わってから順番に伝える（停止中なら永続保持） | スケジュール到来、作業完了・失敗・質問 |
| **`DropIfBusy`** | 会話中・発話中なら邪魔せず破棄 | アバターへの軽いタッチ、日常の画面見守り |
| **`Background`** | すぐ喋らず、`AmbientState` や文脈材料として静かに保持 | 定常的な環境データ、細かい作業途中ログ |

---

## ④ 記憶・心・スキル・性格成長の統合モデル

[mind.md](mind.md) の優れた不変条件（`Profile` 不変・重要度 `0〜10`・楽観的ロック・物理消去・4 層プロンプト配置）を土台に、**「変化スピードによる 3 層の性格・心」「3 スコープの長期知識」「2 スピードの統合リフレクション」** へ発展させます。

### 4-1. 性格と心の 3 層タイムスケール

| 層 | 役割 | 変化の速さ・ルール | プロンプト配置 |
| --- | --- | --- | --- |
| **1. `Profile`** | 生まれ持った人格の核・初期設定（配布データ） | **不変**（絶対に崩さない Core / 原点） | 静的先頭（キャッシュ対象） |
| **2. `Growth`** | 対話・共同作業で育った性格・口調・距離感・口癖・価値観の傾き | **超低速**（長期熟成 `Slow Reflection` のみで少しずつ更新）。**自然な文章メモのリスト**として `Profile` からの差分で保持（履歴確認・個別リセット可） | 静的先頭（キャッシュ対象） |
| **3. `Mind`** | 今の気分・直近の関心・関係性の手触り | **中〜高速**（日々の会話・作業振り返りで更新）。時間経過で `Profile + Growth`（今の普段の自分）へ落ち着く | 動的末尾（非永続注入） |

### 4-2. 長期知識（`Memory` / `Skill`）と共通 3 スコープ

- **`Memory`（エピソード記憶＝事実・出来事）**: 1 事実＝1 件、FTS5 + Vector のハイブリッド想起、重要度 `0〜10`、訂正（`supersedes`）と物理消去（`erase`）を分離。
- **`Skill`（手順書・ノウハウ）**: コンパニオンが経験から学んだスキル（`origin: Learned`、編集・削除可）と、プラグインが同梱する手順書（`origin: Plugin(id)`、`SKILL.md` 相当、読み取り専用）を同一の **`SkillRegistry`** で管理し、段階的開示（名前＋1 行概要 → 必要時に本文取得）で「頭」と「手」の両方から利用。
- **共通の 3 スコープ（可視範囲）**:
  - **`Companion`**: そのコンパニオン個人だけが見える記憶・心・手順。
  - **`Shared`**: 全コンパニオン共通のユーザー事実・共通手順・汎用プラグインスキル。
  - **`Context`**: 特定の `Workspace` や `Node` に紐づく知識・手順。その対象を扱うときだけ優先想起され、普段の雑談にノイズとして混ざらない。

### 4-3. 2 スピードの振り返りループ

```mermaid
flowchart TB
  RAW["一次経験: 会話ログ / WorkSession / AmbientState"]

  FAST["短期リフレクション（会話区切り ＋ Work完了・失敗後の Work Reflection）<br/>※作業実行中の「手」には記憶・心の直接書込を許さない（インジェクション防止）<br/>→ Memory（事実）・Skill（手順）・Mind（今の気分）を provenance 付きで蒸留"]

  SLOW["長期熟成（Slow Reflection：一定量の記憶・Mind が蓄積したとき）<br/>→ 一過性の気分ではなく繰り返された傾向だけを抽出し、<br/>   Profile の核を守りつつ Growth（文章メモ）を少しずつ更新"]

  RAW --> FAST --> SLOW
```

---

## ⑤ ホスト設定とコンパニオン設定の境界（モデル割り当て）

従来の「コンパニオンごとに 9 個のモデルロールを個別保持する」構造を廃止し、**「ホスト全体の設定」** と **「コンパニオンごとの個性＋任意上書き」** に分離します。あわせて、**会話・判定系統** と **作業（Work）系統** を完全に分離します。

### 5-1. 2 つのエージェントループ ＋ 4 つの単体コンポーネントとモデルの対応

```mermaid
flowchart LR
  subgraph HeadSide["会話・判定系統（頭・目・承認）"]
    L_HEAD["① 頭: DialogueEngine<br/>・本編 / 圧縮 / 記憶整理 / 成長 / Work Reflection<br/>・初動: QuickReply (音声時のみ)"]
    U_DEC["③ 判定器<br/>・Perception Triage (目)<br/>・Approval AutoAssessor (Auto安全判定)"]

    S_DLG["Dialogue<br/>(キャラ上書き → ホスト既定・必須)"]
    S_FAST["Fast (ホスト設定・任意)"]
    S_DEC["Decision (ホスト設定・任意)"]

    L_HEAD -- "本編・整理・成長" --> S_DLG
    L_HEAD -- "QuickReply (未設定ならOFF)" --> S_FAST
    U_DEC --> S_DEC -.-> S_FAST -.-> S_DLG
  end

  subgraph WorkSide["作業系統（手：Fast / Decision とは完全独立）"]
    L_HAND["② 手: WorkHarness<br/>(メイン作業・サブエージェント)"]

    S_WS["Work::Standard<br/>(未設定 → Dialogue)"]
    S_WL["Work::Light<br/>(未設定 → Work::Standard)"]
    S_WD["Work::Deep<br/>(未設定 → Work::Standard)"]

    L_HAND -- "軽め" --> S_WL -.-> S_WS
    L_HAND -- "ふつう" --> S_WS
    L_HAND -- "本気" --> S_WD -.-> S_WS
  end

  subgraph InfraSide["音声・記憶インフラ（単体）"]
    U_STT["④ 耳: Transcriber"] --> S_STT["STT (ホスト共通)"]
    U_TTS["⑤ 声: SpeechStream"] --> S_TTS["TTS (キャラ声 → ホスト既定)"]
    U_EMB["⑥ 記憶索引: EmbeddingModel"] --> S_EMB["Embedding (ホスト共通)"]
  end
```

### 5-2. 設定項目の配置（ホスト全体 vs コンパニオンごと）

**ホスト全体の設定**:
- **`STT`（音声認識）** / **`Embedding`（記憶索引）**: ホスト全体で 1 つ（全キャラの `Shared` / `Context` 記憶でベクトル空間を統一）。
- **`Default Dialogue`（既定の会話モデル・必須）**: 通常応答の既定値。会話の圧縮（Compaction）・記憶整理・長期成長（`Slow Reflection`）・作業振り返り（`Work Reflection`）も専用枠を設けずそのまま同じ会話モデルで行う。
- **`Default TTS`（既定の音声合成モデル）**: 読み上げモデルの既定値。
- **`Fast`（軽い処理モデル・任意）**: 音声の相槌（`QuickReply`）専用（未設定時は 2 重待ち防止のため `QuickReply` をオフにする）。また `Decision` 未設定時の判定器フォールバック先。
- **`Decision`（判定モデル・任意）**: 目の選別（`Perception Triage`）と Auto 安全判定（`AutoAssessor`）用（軽量 LLM でも専用分類器でも可）。未設定時は `Fast` → `Dialogue` へフォールバック（画像必須時に非対応なら画像対応の `Dialogue` へ）。
- **`Default Work`（既定の作業設定）**: 使う `WorkHarness` ＋ 3 段階ギア（`Light` / `Standard` / `Deep` のモデル ＆ 思考量 `effort`）。**`Fast` / `Decision` とは独立**し、`Light` / `Deep` 未設定時は `Work::Standard` → `Dialogue` へフォールバック。

**コンパニオンごとの設定**:
- **必須の個性**: 姿（`Avatar`）・心（`Profile` / `Growth` / `Mind`）・声（`Voice`：話者・速さ・声の調整。使う TTS モデルもキャラ別に上書き可）。
- **任意の上書き**（未指定ならホスト既定を継承）: `Dialogue`（会話モデル）・`Work`（作業ハーネス ＋ 3 段階ギア）。

---

## 実装しながら検証・見直しするポイント（仮決定メモ）

1. **Progressive Disclosure の自動しきい値**: 何ツール（または何トークン）を超えたら全展開から遅延開示へ切り替えるか、および `node_load` / `tool_search` の具体的なツール仕様。
2. **音声と Body 演出の同期プロトコル**: 音声チャンク（PCM パケット）にタイムスタンプ／マーカー ID を乗せて同期するか、文単位イベントで同期するか。
3. **長期熟成（`Slow Reflection`）の発火条件と上限**: 何回の短期リフレクション（または経過日数）ごとに走らせるか、`Growth` メモの件数上限と整理（統合・陳腐化）ルール。
4. **Watch（イベント購読）の汎用スキーマ**: Presence のウィンドウ監視や Node のセンサー閾値監視を統一的に宣言・登録するデータ形式。

---

## 現行実装との差分（2026-12-22 時点）

この文書の概念（`Presence` / `Node`・`Stimulus` と注意層・心の 3 層・インライン `Expression` ストリーム）は、まだ実装されていません。コード上の `Expression` は、アバターの表情を変える既存のコマンドで、この文書の `Expression` とは別物です。

ほかの 3 本の設計書（ツールと承認 → プロバイダ → ハーネス）を実装したあとに着手する予定です。順序と理由、見つかっている問題は [抽象化設計の実装着手計画](implementation-plan.md) を参照してください。
