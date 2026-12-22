# モデルプロバイダの抽象化設計（仮決定）

> **ステータス**: 仮決定（設計方針の合意メモ）。実装を進めながら細部の違和感やエッジケースが見つかった場合は、この文書を随時見直して更新します。**後方互換性は考慮しません**（旧 `Connection` の `adapter`/`plugin_id`/`provider` 混在や旧 `ModelParams` の互換維持・移行は不要とします）。

この文書は、クラウド・ローカル推論エンジン・プラグインを区別なく扱うための **モデルプロバイダ（Provider）層の抽象化設計** をまとめたものです。

- 以前の計画（[モデルプロバイダを統一する変更計画](model-providers.md)）で見送られていた「役割ごとの trait」「`ProviderSpec`」「ローカル推論のエンジン別分離」を取り戻しつつ、プラグイン JSON-RPC の完全対等化と他プロジェクトの知見（LiveKit / Dify / Vercel AI SDK / Pipecat）を統合しています。
- 関連文書: [根本概念アーキテクチャ](core-concepts.md)・[ツール・Node・承認エンジンの抽象化設計](tool-and-approval-abstraction.md)・[エージェントループ・Work Harness の抽象化設計](harness-abstraction.md)・[プラグイン拡張の設計](plugins.md)・[設定の API を作り直す変更計画](settings-service.md)・[ローカル推論ランタイム](local-models.md)

---

## 1. 解決したい現状の課題

現行の実装では、プロバイダの「出どころ（組込 / ローカル / プラグイン）」「実行場所（外部 HTTP / 子プロセス）」「役割（LLM / Embedding / TTS / STT）」が `Connection`（proto）と `Adapter` enum（`apps/ene-host/src/model.rs`）に混在しています。

| 課題 | 現行で起きていること |
| --- | --- |
| **型と責務の混在** | `Connection` 1 つにモデルプロバイダ・MCP・Web 検索・ACP エージェントの全フィールドが同居している |
| **分岐の散在** | `Adapter::Plugin` / `Adapter::Voicevox` / `Adapter::Local` などの `match` 分岐が `model.rs` / `response.rs` / `voice/synthesis.rs` / `voice/session.rs` / `voice/transcription.rs` やクライアント UI に漏れている |
| **プラグインの非対称性** | `plugin.json` の `api` 宣言型は `plugin_id` を落として組み込み扱いになるため、プラグイン無効化時に `command` 型だけ止まり `api` 型が動き続ける |
| **設定スキーマの固定化** | `ene-rpc` の `ModelParams` が `deny_unknown_fields` で 6 項目固定のため、新エンジンやプラグインが独自設定項目を申告できない |
| **ローカル推論の特殊扱い** | `local` 1 接続の中に 4 エンジン（llama / whisper / speech / voicevox）を詰め込んでおり、`ProviderService::install` 等にも `connection_id == "ene-local"` のハードコードが残っている |

---

## 2. 設計方針（4 つの柱）

1. **責務の分離**: モデル提供元（LLM / Embedding / TTS / STT）だけを **`Provider`** として独立させ、MCP・Web 検索・ACP エージェント（`Connection`）とは proto・永続化・Rust 型のすべてで分離する。
2. **直交する 3 軸の組み合わせ**: どのプロバイダも **「どこで動くか（Runtime）」「どう話すか（Protocol）」「導入管理があるか（Installer）」** の組み合わせで表し、「組み込みかプラグインか」を実行経路の分岐に持ち込まない。
3. **Bound Model ＋ 3 層スキーマ駆動設定**: エンジン固有設定を無理に共通 struct へ押し込まず、**設定項目の表し方（`SettingField`）** だけを統一する。値は生成時に各実装へ焼き込み（Bound Model）、呼び出し側には漏らさない。
4. **呼び出し側の純粋化**: 会話・記憶・音声の各モジュールは **4 つの役割 trait** だけを参照する。Streaming / 非 Streaming や特殊タグによる抑揚制御の差も trait と共通アダプタの裏に吸収する。

---

## 3. 全体アーキテクチャ

```mermaid
flowchart TB
  subgraph Config["永続化・設定 (proto / SQLite)"]
    direction LR
    P_CONF["Provider<br/>(モデル提供元のみ)<br/>provider_type / endpoint / auth / options_json"]
    P_SEL["ModelSelection<br/>(役割割り当て)<br/>provider_id / model / params_json"]
    P_VOICE["Companion.voices[]<br/>(エンジン×モデルごとの声)<br/>provider_type / model / voice / speed / params_json"]
    P_PLUG["Plugin (Host)<br/>id / enabled / manifest"]
  end

  subgraph Registry["層1: 定義・登録 (ProviderRegistry)"]
    SPEC["ProviderSpec<br/>・id: ProviderTypeId<br/>・origin: Builtin | LocalManaged | Plugin(id)<br/>・ui_group (例: 'local')<br/>・settings: Vec&lt;SettingField&gt;<br/>・supported_kinds"]
    MP["trait ModelProvider<br/>・spec() / list_models() / get_model()<br/>・language() / embedding() / synthesizer() / transcriber()<br/>・installer() -> Option&lt;&dyn ModelInstaller&gt;"]
    SPEC --- MP
  end

  subgraph Roles["層2: 役割 trait（Bound Model）"]
    direction LR
    LM["trait LanguageModel<br/>stream() / complete()<br/>capabilities()"]
    EM["trait EmbeddingModel<br/>embed(inputs, purpose)"]
    SS["trait SpeechStream<br/>speech_guide() / open()<br/>(SentenceSynthesizerは<br/>SentenceStreamAdapterで自動変換)"]
    TR["trait Transcriber<br/>transcribe(pcm_16k)"]
    IN["trait ModelInstaller<br/>install / cancel / uninstall"]
  end

  subgraph Consumers["層3: 使う側（プラグインもエンジン種別も知らない）"]
    direction LR
    U1["chat / work"]
    U2["memory"]
    U3["voice/speech.rs"]
    U4["voice/transcription.rs"]
  end

  P_PLUG --> Registry
  P_CONF --> MP
  P_SEL --> MP
  P_VOICE --> MP

  MP --> LM --> U1
  MP --> EM --> U2
  MP --> SS --> U3
  MP --> TR --> U4
  MP -.-> IN
```

---

## 4. Provider の識別・登録・マトリクス

### 4-1. 単一の識別子 `ProviderTypeId`

従来の `adapter` / `plugin_id` / `provider` の 3 フィールドを廃止し、すべてのプロバイダ定義を **名前空間付きの単一 ID (`ProviderTypeId`)** で識別します。

- 組み込みリモート: `builtin:openai`, `builtin:openai-compatible`, `builtin:anthropic`, `builtin:gemini`, `builtin:openrouter`, `builtin:sakura`, `builtin:voicevox-remote`, `builtin:raw-stt`
- ホスト管理ローカル: `local:llama`, `local:whisper`, `local:speech`, `local:voicevox`
- プラグイン由来: `plugin:<plugin_id>:<provider_id>`（`api` 宣言型も `command` 型も共通）

**これにより得られる性質**:
- プラグインが組み込みと同じ ID を名乗れないため、資格情報の送信先照合（`receiver`）が構造的に安全になる。
- プラグインを無効化すると、`api` 宣言型も `command` 型も `ProviderRegistry` から消え、どちらも同じ挙動で利用不可になる。
- ホスト内部ではローカル推論をエンジン別の独立した `Provider` として綺麗に分離し、`ProviderSpec.ui_group = "local"` のようなメタデータを付与する。**クライアント側で「この PC」として 1 つにまとめて見せるか個別に並べるかは UI 層の自由な表現に委ねる。**

### 4-2. プロバイダ構成マトリクス

| `ProviderTypeId` | `origin` | Runtime（実行場所） | Protocol（通信形式） | `Installer` |
| --- | --- | --- | --- | --- |
| `builtin:openai` / `anthropic` / `gemini` / `openrouter` | Builtin | Remote HTTP | Rig Native | なし |
| `builtin:openai-compatible` / `sakura` | Builtin | Remote HTTP | OpenAI 互換（Sakura TTS は VOICEVOX） | なし |
| `builtin:voicevox-remote` | Builtin | Remote HTTP | VOICEVOX HTTP | なし |
| `builtin:raw-stt` | Builtin | Remote HTTP | Raw WAV HTTP | なし |
| `local:llama` | LocalManaged (`ui_group: "local"`) | Managed Process（メモリ/GPU 予算あり） | OpenAI 互換 (+ llama STT / embed prefix) | `LocalInstaller` |
| `local:whisper` | LocalManaged (`ui_group: "local"`) | Managed Process（メモリ/GPU 予算あり） | Whisper HTTP (`/inference`) | `LocalInstaller` |
| `local:speech` | LocalManaged (`ui_group: "local"`) | Managed Process（メモリ/GPU 予算あり） | OpenAI 互換 (+ `keywords[]`) | `LocalInstaller` |
| `local:voicevox` | LocalManaged (`ui_group: "local"`) | Managed Process（メモリ/GPU 予算あり） | VOICEVOX HTTP | `LocalInstaller` |
| `plugin:<id>:<prov>`（`api` 宣言型） | `Plugin(id)` | Remote HTTP | 宣言された組込 Protocol を再利用 | なし |
| `plugin:<id>:<prov>`（`command` 型） | `Plugin(id)` | Managed Process（共通プロセス監督） | Plugin JSON-RPC | モデルに `download` があれば共通インストーラ |

### 4-3. `ModelProvider` trait（概念設計）

```rust
pub(crate) trait ModelProvider: Send + Sync {
    fn spec(&self) -> &ProviderSpec;

    async fn list_models(
        &self,
        ctx: &ProviderContext,
        role: Option<ModelKind>,
    ) -> Result<Vec<ModelInfo>>;

    async fn get_model(
        &self,
        ctx: &ProviderContext,
        model_id: &str,
        kind: ModelKind,
    ) -> Result<ModelInfo>;

    async fn language(
        &self,
        ctx: &ProviderContext,
        selection: &BoundSelection,
    ) -> Result<Arc<dyn LanguageModel>> {
        Err(unsupported_kind(ModelKind::Language))
    }

    async fn embedding(
        &self,
        ctx: &ProviderContext,
        selection: &BoundSelection,
    ) -> Result<Arc<dyn EmbeddingModel>> {
        Err(unsupported_kind(ModelKind::Embedding))
    }

    async fn speech(
        &self,
        ctx: &ProviderContext,
        selection: &BoundSelection,
        voice: &VoiceConfig,
    ) -> Result<Arc<dyn SpeechStream>> {
        Err(unsupported_kind(ModelKind::Synthesis))
    }

    async fn transcriber(
        &self,
        ctx: &ProviderContext,
        selection: &BoundSelection,
    ) -> Result<Arc<dyn Transcriber>> {
        Err(unsupported_kind(ModelKind::Transcription))
    }

    /// モデルのダウンロード・更新・削除に対応する場合のみ Some を返す。
    fn installer(&self) -> Option<&dyn ModelInstaller> {
        None
    }
}
```

---

## 5. 設定の 3 層スキーマとバリデーション

設定を **「接続（Provider）」「使い方（Model）」「声（Voice）」** の 3 層に分け、固定の `ModelParams`（`deny_unknown_fields`）を廃止します。代わりに、各プロバイダ・モデルが申告した `Vec<SettingField>` に対して汎用バリデーションを行い、クライアント UI もそのスキーマから動的にフォームを描画します。

| 層 | スキーマ宣言元 | 保存先 | 主な項目の例 |
| --- | --- | --- | --- |
| **① Provider 設定**（どう繋ぐか） | `ProviderSpec.settings` | `Provider.options_json` | OpenAI 互換の `api` (`chat`/`responses`)、Raw STT の `path`、ローカルエンジンの GPU バックエンド |
| **② Model 設定**（どう使うか） | `ModelInfo.settings` | `ModelSelection.params_json` | `reasoning_effort`、`dimensions`、未知モデルの `image_input`、`language`、`keywords`、`extra_body` |
| **③ Voice 設定**（どう喋るか） | `VoiceCatalog.settings` | `Companion.voices[].params_json` | VOICEVOX の `pitch`/`intonation`/`volume`、OpenAI の `instructions`、Irodori の `seed`/`num_steps`、`speech_guide`、`speech_markup` |

### `SettingField` の型体系

| Type | 用途・補助フィールド |
| --- | --- |
| `Text` | 1 行テキスト（`default_value`） |
| `LongText` | 複数行テキスト（`instructions`・`speech_guide` 等） |
| `Bool` | 真偽値（未知モデルの `image_input` 手動指定等） |
| `Choice` | 選択肢（`choices: Vec<{value, label}>`） |
| `Number` | 数値（`min`・`max`・`step`・`default_value`） |
| `List` | 文字列配列（STT の `keywords` 等） |

### 記憶ベクトル識別 (`Space::of`) との整合
- 埋め込みベクトルの互換性キーは `Provider.options_json`（接続方法の設定）を含めず、**`provider_type` ＋ `endpoint` ＋ `model` ＋ Embedding の `params_json`** のみで計算します。無関係なプロバイダ設定を変えても既存ベクトルが失効しないようにします。

---

## 6. 役割ごとの実行 trait 設計

すべての役割で **Bound Model パターン**（インスタンス作成時に `params_json` を各実装固有の型へデシリアライズして内部保持する）を採用します。

### 6-1. `LanguageModel`（LLM）

- **Streaming 1 本化**: コアメソッドは `stream()` 1 本のみ。非ストリーミング呼び出し `complete()` はストリームを集約する共通デフォルト実装とする。非ストリーミング専用バックエンドは応答全体を 1 チャンクとして流す。
- **能力の自己申告**: `capabilities()` で `image_input` / `context_window` / `max_output_tokens` を返し、呼び出し側はモデル名やプロバイダ名を見ない。
- **プロンプトキャッシュ鍵**: `Model` の可変状態に持たせず、`CompletionRequest.cache_key: Option<String>` として毎リクエストのヒントで渡す。

```rust
pub(crate) struct LanguageCapabilities {
    pub image_input: bool,
    pub context_window: u32,
    pub max_output_tokens: u32,
}

pub(crate) enum CompletionEvent {
    TextDelta(String),
    Finished(CompletionResponse),
}

pub(crate) trait LanguageModel: Send + Sync {
    fn capabilities(&self) -> &LanguageCapabilities;

    fn stream<'a>(
        &'a self,
        request: CompletionRequest,
        cancel: &'a CancellationToken,
    ) -> Pin<Box<dyn Stream<Item = Result<CompletionEvent>> + Send + 'a>>;

    async fn complete(
        &self,
        request: CompletionRequest,
        cancel: &CancellationToken,
    ) -> Result<CompletionResponse> {
        // stream() を最後まで集約して Finished を返す共通実装
    }
}
```

### 6-2. `EmbeddingModel`（埋め込み）

- ドキュメント保存用か検索クエリ用か（`EmbedPurpose`）だけを抽象に含め、ローカルモデルの `query:` / `passage:` プレフィックス付与や `dimensions` の扱いは各実装に閉じ込めます。

```rust
pub(crate) enum EmbedPurpose {
    Document,
    Query,
}

pub(crate) trait EmbeddingModel: Send + Sync {
    fn dimensions(&self) -> Option<u32>;

    async fn embed(
        &self,
        inputs: Vec<String>,
        purpose: EmbedPurpose,
        cancel: &CancellationToken,
    ) -> Result<Vec<Vec<f64>>>;
}
```

### 6-3. `SpeechStream` ＋ `SentenceSynthesizer` ＋ `SentenceStreamAdapter`（TTS）

TTS は **「普段の声設定（スキーマ駆動 `params`）」「発言途中の特殊タグ（`SpeechGuide` 自己申告）」「音声の流し方（LiveKit 式 `SentenceStreamAdapter`）」** の 3 つに責務を分けます。

```mermaid
flowchart LR
  subgraph Impl["プロバイダ実装側"]
    S1["簡単: trait SentenceSynthesizer<br/>(VOICEVOX / OpenAI / Gemini / 通常プラグイン)<br/>1文 -> AudioChunkストリーム"]
    S2["高度: trait SpeechStream<br/>(streaming_tts プラグイン / 将来のWS TTS)<br/>文字ストリーム -> AudioChunkストリーム"]
  end

  ADAPT["SentenceStreamAdapter<br/>(ホスト共通ラッパー)<br/>・SpeechChunker（タグ途中で切らない文分割）<br/>・短文フレーズキャッシュ<br/>・先読み(PREFETCH) & Gate制御"]

  PLAY["voice/speech.rs<br/>(常に SpeechStream 1種類だけ扱う)"]

  S1 --> ADAPT --> PLAY
  S2 --> PLAY
```

- **共通項目と固有項目の境界**: 共通フィールドは **話者 (`voice`)** と **速さ (`speed`：`before_speech` Hook が上書きするため)** のみ。音高・抑揚・話し方の指示・`seed` 等はすべて `VoiceCatalog.settings` で申告し、`Voice.params_json` を各実装が独自に解釈する。
- **特殊タグ（`<happy>`, `[laughs]`, 絵文字等）**: 共通の中間タグへの翻訳は行わず、各モデルが **`SpeechGuide`（LLM への書き方指示 `instructions` ＋ 画面表示・履歴から除去する `markup` 種別）** を自己申告する（[speech_guide.rs](../../crates/ene-core/src/speech_guide.rs) の仕組みを `SpeechStream` のメソッドへ統合）。
- **再生側の 1 本化**: 1 文合成しかできないエンジンは `SentenceSynthesizer` を実装し、ホスト共通の `SentenceStreamAdapter` で自動ラップして `Arc<dyn SpeechStream>` として返す。これにより `voice/speech.rs` から「セッション型 vs 1 文型」の二重経路が消える。

```rust
/// 再生側（voice/speech.rs）が参照する唯一のインターフェース
pub(crate) trait SpeechStream: Send + Sync {
    fn speech_guide(&self) -> &SpeechGuide;

    async fn open(
        &self,
        speed_override: Option<f32>,
        cancel: &CancellationToken,
    ) -> Result<SpeechSession>;
}

/// 1文合成エンジンが実装するシンプルなインターフェース
pub(crate) trait SentenceSynthesizer: Send + Sync {
    fn speech_guide(&self) -> &SpeechGuide;

    /// フレーズキャッシュの識別鍵（Voice 全体を含む。None ならキャッシュしない）
    fn cache_identity(&self) -> Option<&str>;

    fn synthesize_sentence<'a>(
        &'a self,
        text: &'a str,
        position: SentencePosition,
        gate: Option<SynthGate>,
        speed_override: Option<f32>,
        cancel: &'a CancellationToken,
    ) -> Pin<Box<dyn Stream<Item = Result<AudioChunk>> + Send + 'a>>;
}
```

### 6-4. `Transcriber`（STT）

- 16 kHz モノラル PCM へのリサンプルだけ呼び出し側で共通化し、WAV エンコード・multipart 構築・Raw POST・`language` / `keywords[]` 付与・`<asr_text>` タグ除去などはすべて各実装の内部に閉じ込めます。

```rust
pub(crate) trait Transcriber: Send + Sync {
    async fn transcribe(
        &self,
        pcm_16k_mono: Vec<u8>,
        cancel: &CancellationToken,
    ) -> Result<String>;
}
```

### 6-5. `ModelInstaller`（モデル導入管理）

- ローカル推論エンジンだけでなく、ダウンロード対象モデルを宣言するプラグインも共通の `ModelInstaller` 経由で `ProviderService` から操作できるようにします（`connection_id == "ene-local"` の決め打ちを廃止）。
- 実際のダウンロード・SHA-256 検証・展開・進捗・キャンセル・削除はホスト側の共通基盤が実行します。

---

## 7. プラグイン JSON-RPC プロトコル拡張仕様

プラグインのプロバイダを組み込みと 100% 対等にしつつ、**簡易プラグインを最小コードで書ける気軽さ（グレースフル・フォールバック）** も両立します。

### 7-1. `plugin.json` のプロバイダ宣言拡張

```jsonc
{
  "id": "acme-tts",
  "name": "Acme 音声",
  "kinds": ["tts"],
  "command": ["./acme-tts"],
  "streaming_tts": true,
  "endpoint": { "default": "", "editable": false },  // 省略可
  "auth": "optional",                                // "required" | "optional" | "none"
  "settings": [                                      // プロバイダ設定（省略可）
    { "key": "region", "label": "リージョン", "type": "choice",
      "choices": [{ "value": "jp", "label": "日本" }], "default_value": "jp" }
  ]
}
```

### 7-2. JSON-RPC メソッドの拡張とフォールバック

| メソッド | 拡張内容 | 最小実装時のフォールバック |
| --- | --- | --- |
| `models/list` | `{ models: [{ id, label?, kinds?, capabilities?, settings?, download?, license?, license_url? }] }` を返せる | `{ models: [{ id }] }` のみ返せば、label=id・既定 capabilities・空 settings で補完 |
| `voices/list` *(新設)* | `params: { model }` → `{ voices: [{ id, label, group? }], custom_voice?, speed?, settings?, default_speech_guide?: { instructions, markup } }` | メソッド未実装（`-32601`）時は `custom_voice: true`, `speed: true`, 既定 `SpeechGuide` で補完 |
| `generate` | `params` に `model_params`（モデル設定 JSON）と `cache_key` を追加 | 未知フィールドは無視してよい |
| `embed` | `params` に `purpose: "document" \| "query"` と `model_params` を追加 | 同上 |
| `synthesize` / `synthesize/open` | `voice`, `speed`, `params`（Voice 設定 JSON）と、導入済みモデルなら `model_files` を渡す | 既存どおり |
| `transcribe` | `model_params`（`language` や独自設定）と、導入済みモデルなら `model_files` を渡す | 既存どおり |

### 7-3. プラグインのモデルダウンロード（ホスト代行方式）

- プラグインは `models/list` の各要素に `download: { files: [{ name, url, sha256, size_mb }], memory_mb, rank? }` を宣言するだけ（URL は HTTPS 必須、SHA-256 必須）。
- ダウンロード・SHA-256 照合・保存・削除・進捗表示はホストの共通基盤が代行し、実行時に検証済みファイルのローカルパスマップ（`model_files`）をプラグインへ渡します。

---

## 8. `proto` / 永続化モデルの分離方針

- `host.proto` および SQLite の保存モデルでも、**`Provider`**（モデル提供元）を **`Connection`**（MCP HTTP / MCP Stdio / Web 検索 / ACP エージェント）から分離します（[model-providers.md](model-providers.md#ホスト-api)・[settings-service.md](settings-service.md#外部との接続) と整合）。
- `Provider` メッセージは `provider_type`（`ProviderTypeId`）1 つでプロバイダ定義を指し、`adapter` / `plugin_id` / `provider` の 3 項目は廃止します。
- `ProviderService` は `Provider` の CRUD・`List`（プリセット一覧）・`ListModels`・`GetModel`（話者一覧含む）・`Test`・`Install` / `CancelInstall` / `Uninstall` を統一的に受け持ちます。

---

## 9. 参考にした他プロジェクトの知見

設計にあたって代表的な AI アプリ・フレームワークを比較し、以下を取り入れ／見送りました。

| プロジェクト | 取り入れた要素 | ene 独自の調整 |
| --- | --- | --- |
| **Vercel AI SDK** | `Language` / `Embedding` / `Speech` / `Transcription` の 4 役割分離、固有オプションの素通し | 呼び出しごとではなく生成時バインド（Bound Model）＋スキーマ検証 |
| **Dify** | 接続設定（`credential_form_schemas`）とモデル設定（`parameter_rules`）のスキーマ宣言による UI 自動生成 | コンパニオンの「声」層を加えた 3 層スキーマに拡張 |
| **LiveKit Agents** | 非ストリーミング TTS を共通アダプタ（`StreamAdapter`）で包んで再生側を 1 本化する構成 | `SentenceStreamAdapter` にフレーズキャッシュ・`Gate` 制御も統合 |
| **Pipecat** | 共通 `InputParams` を廃止してプロバイダ固有設定へ移行した教訓、タグ途中で文を割らない集約 | 共通中間感情タグ（RCS）への翻訳は採らず、新 TTS / プラグインの表現力を活かす **`SpeechGuide` 自己申告方式** を採用 |
| **OpenClaw** | マニフェスト駆動の Capability 登録と、外部エージェント（Harness）をモデルプロバイダから切り離す構造 | — |

---

## 10. 実装しながら検証・見直しするポイント（仮決定メモ）

実装フェーズに入った際、以下の細部は実コードとテストを見ながら柔軟に調整します。

1. **`SentenceStreamAdapter` のイベント粒度**: 字幕キャプションの区切りや文間無音（`TAIL_SILENCE`）を `AudioChunk` のメタデータで流すか、セッションイベント enum（`Audio` / `Caption` / `SentenceBoundary`）にするか。
2. **作業ロールでのモデル vs ACP エージェント選択**: `Provider` と `Connection` を分離した際、コンパニオンの作業担当を `Companion.work`（`oneof { ModelSelection model; string agent_connection_id; }`）へ切り出すタイミング（`settings-service.md` の作業項目 6 と連動）。
3. **プロセス監督の統合範囲**: `local/supervisor.rs`（HTTP サーバー起動＋メモリ/GPU 予算）と `plugins/provider.rs` の `Processes`（stdio JSON-RPC 起動）をどこまで 1 つの `ManagedProcessSupervisor` に共通化するか。
4. **`rig_core` との境界**: `LanguageModel` 等の trait 内部で `rig_core` の型（`CompletionRequest` / `CompletionResponse`）をそのまま使うか、ene 独自の薄い型で包むか。

---

## 11. 現行実装との差分と既知の問題（2026-12-22 時点）

通信方式の部分だけ実装しました（`refactor/simplify-special-cases`）。

- **Protocol**: `apps/ene-host/src/model/protocol.rs` の列挙 `Protocol` が rig（組み込みのサービスと OpenAI 互換サーバー）・VOICEVOX・プラグインの 3 つを持ち、どのアダプターがどれを使うかは `apps/ene-host/src/model/adapters.rs` の表（1 サービス 1 行）で決まります。会話・記憶・読み上げ・聞き取りはアダプターの名前を見ません。
- **設定項目の申告**: `ProviderPreset.settings` と `connection_id` をホストが送るので、設定画面はアダプターの名前（`openai-compatible`・`local`・`plugin`）を知りません。導入の失敗は英文ではなく `ErrorReason` で届きます。
- **trait にしなかった理由**: [LiveKit Agents](https://docs.livekit.io/agents/models/) は役割ごとの基底クラスとプラグイン、[LiteLLM](https://docs.litellm.ai/docs/contributing/adding_openai_compatible_providers) は互換サービスを設定の行だけで足す形です。ene の方式は 3 つに限られ、外から足すのはプラグインの方式が担うため、閉じた列挙と設定の表にしました。役割ごとの trait も試しましたが、同じ関数の形を何度も書くことになり約 200 行多くなりました。

残っているのは、`Provider` と `Connection` の分離、`ProviderTypeId`、ローカル推論の役割ごとの分解です。

PR スタックの検証と Windows 実機確認で、この設計に関わる次の問題が見つかっています。詳細と段階計画は [抽象化設計の実装着手計画](implementation-plan.md) を参照してください。

- **デバッグ版の音声モデルが読み込めない**（B3）: クライアント起動時に「the ONNX runtime could not start」となり、音声検出が使えなかった。`SpeechStream` / `Transcriber`（§6-3・§6-4）へ移すときに、ランタイムの探索と失敗時の表示を見直す。
