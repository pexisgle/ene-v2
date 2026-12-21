# モデルプロバイダを統一する変更計画

この文書は、クラウド・ローカル推論・VOICEVOX・プラグインを同じ「プロバイダ」として扱う変更の設計をまとめた計画です。ホスト内部で、使う側が `plugin()`・`is_voicevox()`・接続の種類の文字列を調べずに済むようにし、`engine_for_model` と `speech:`・`llama:` などの指定子を削除しました（2026-12-11）。その後、作業項目の 1・5〜12 を実装しました（2026-12-12）。`ProviderService` が接続とモデルの一覧・導入・取り消し・削除を受け持ち、`LocalRuntimeService` はなくなりました。VOICEVOX はほかのエンジンと同じくホストが導入して起動します。声はモデルごとの `Voice` になり、話者の一覧と声の設定項目は `GetModel` の `voices` で返します。読み上げる返答の書き方（`SpeechGuide`）は既定で全エンジン共通で、声の設定の `speech_guide`・`speech_markup` で変えられます。

作業項目の 2〜4 は、実装で次のように判断しています。

- 役割ごとの trait と `ProviderSpec` は作らず、今の `Adapter` の列挙を残しました。分岐は `Model` の 1 か所に集まっていて、trait にしても行数が増えるだけのためです。
- `local` は llama.cpp・whisper.cpp・speech.cpp に分けず、1 つの接続のままです。利用者からは 1 つの「この PC」として見えるほうが簡単なためです。
- ダウンロードは順番待ちにせず、同時に 1 つだけにしました。一覧にないモデルの追加も加えていません。
- 接続テスト（`Probe`）は、MCP も含めて 1 つの RPC のまま `SettingsService` に残しました。実装が終わったら、内容を [ローカル推論ランタイム](local-models.md) と [ホスト API](../api.md) へ移して、この文書を削除します。

対象はモデルを提供する接続です。MCP・Web 検索・ACP エージェントの接続は含みません。作業の役割にはエージェントも割り当てられます（[作業の担当](settings-service.md#作業の担当)）。

## 方針

- **プロバイダは 1 種類**です。操作の窓口も `ProviderService` の 1 つです。ローカル、VOICEVOX、プラグイン専用の型、画面、サービスは作りません。組み込みでもプラグインでも、同じ役割なら同じ動きをします。
- 動きを分けるのは役割（言語・埋め込み・音声合成・音声認識）だけです。
- 設定は、**プロバイダの設定とモデルの設定を分けます**。クラウドもローカルも同じです。
- **使えるモデルの一覧はプロバイダが持ちます**。未ダウンロードのモデルも含みます。
- ダウンロード・起動・更新・削除の**実行は、ホストの共通の土台**が行います。
- プロバイダごとの違いは、分岐するコードではなく**データ**で表します。
- 使う側（会話・記憶・音声）は、どのプロバイダのモデルかを知りません。
- **後方互換性は考えません。** 保存済みの設定の移行も、proto の欠番の予約もしません。

## 今の問題

| 問題 | 場所 |
| --- | --- |
| プロバイダを表す型がなく、役割が `Connection`・`ProviderPreset`・`Adapter`・`Model` に分散している | `apps/ene-host/src/model.rs` |
| `local` と VOICEVOX は、どちらもホストがサーバーを起動するのに、起動処理が 2 つある | `local/supervisor.rs`、`voice/voicevox.rs` |
| 宣言だけのプラグイン（`api`）は組み込みの接続になり、プラグインを無効にしても動き続ける。独自 API（`command`）のプラグインは止まる | `model/presets.rs` |
| 同じサービスが役割ごとに別の項目として並ぶ（OpenAI、さくら、OpenAI 互換は 4 つずつ） | `model/presets.rs` |
| クライアントにも `local` と VOICEVOX 専用の分岐や画面がある | `settings/local_models.rs`、`connection_row.rs`、`onboarding.rs`、`window.rs` など |
| 声の設定（話者・速さ・音高・style）の意味がエンジンごとに違い、効かない設定も入力できる（[声の設定](#声の設定音声合成)） | `voice/synthesis.rs`、`voice/voicevox.rs` |
| 設定の置き場所が接続とモデル割り当てしかなく、モデルごとに違う設定（`keywords`、`extra_body` など）も接続に入る | `voice/options.rs` |
| VOICEVOX だけ利用者が入れたものを使うため、版や場所の違いで動かないことがある | `voice/voicevox.rs` |

## 考え方：「どこで動くか」と「どう話すか」を分ける

どのプロバイダも、次の 2 つの組み合わせで表せます。**誰が作ったか（組み込みかプラグインか）は、ここに現れません。**

| プロバイダ | どこで動くか（`Server`） | どう話すか（`Protocol`） |
| --- | --- | --- |
| OpenAI | 外部の URL | OpenAI |
| Anthropic | 外部の URL | Anthropic |
| Ollama、Irodori-TTS など | 外部の URL | OpenAI（互換） |
| VOICEVOX 互換（別の PC など） | 外部の URL | VOICEVOX |
| プラグイン（`api` の宣言だけ） | 外部の URL | 宣言した形式 |
| llama.cpp | **ホストが起動** | OpenAI |
| whisper.cpp | **ホストが起動** | Whisper |
| speech.cpp | **ホストが起動** | OpenAI（互換） |
| VOICEVOX | **ホストが起動** | VOICEVOX |
| プラグイン（独自 API の `command`） | **ホストが起動** | ene の JSON-RPC |

- 「ローカル」という 1 つのプロバイダは作りません。llama.cpp・whisper.cpp・speech.cpp・VOICEVOX を**それぞれ 1 つのプロバイダ**にします。1 つにまとめると、ローカルだけモデルごとに話し方が変わる例外が必要になるためです。エンジンを当てる `engine_for_model` と `llama:` などの指定子は不要になります。
- ダウンロード、起動と停止、メモリの管理は、プロバイダの下にある**共通の土台**（今の `local/`）が受け持ちます。
- プラグインの子プロセスも、ホストが起動するサーバーの 1 つです。JSON-RPC は、OpenAI や VOICEVOX と並ぶ話し方の 1 つとして扱います。

```mermaid
flowchart LR
  builtin["組み込みの定義"] --> spec["ProviderSpec"]
  manifest["プラグインの plugin.json"] --> spec
  spec --> provider["Provider"]
  conn["接続<br>保存された設定"] --> provider
  provider --> roles["役割ごとの口<br>言語・埋め込み・音声合成・音声認識"]
  use["会話・記憶・音声"] --> roles
```

## ホスト内部の設計

### 定義：組み込みもプラグインも同じ型にする

プロバイダの定義は `ProviderSpec` の 1 種類です。組み込みはホストの表から、プラグインは `plugin.json` から作り、1 つの一覧にまとめます。違いは出どころだけで、一覧に入った後は区別しません。

```rust
struct ProviderSpec {
    id: String,                  // 組み込み "openai"、プラグイン "acme/acme-tts"
    label: String,
    server: ServerSpec,
    settings: Vec<SettingField>, // プロバイダの設定
    roles: Vec<RoleSpec>,
}

enum ServerSpec {
    Remote { endpoint: String }, // 外部の URL
    Managed(Launch),             // ホストが起動（エンジン、またはプラグインの command）
}

struct RoleSpec {
    kind: ModelKind,             // 役割
    protocol: Protocol,          // この役割での話し方
}

struct ModelInfo {
    id: String,
    kind: ModelKind,
    metadata: ModelMetadata,     // モデルの性質（利用者は変えない）
    settings: Vec<SettingField>, // モデルの設定
    download: Option<Download>,  // ダウンロードが要るモデルだけ
}

struct Download {
    files: Vec<Artifact>,        // URL・SHA-256・大きさ
    memory_mb: u64,              // 動かすときのメモリの目安
    rank: u8,                    // おすすめの順
}
```

- 接続は `adapter`・`plugin_id`・`provider` の代わりに、`ProviderSpec.id` の 1 項目（`type`）でプロバイダを指します。
- プラグインの ID には必ずプラグイン名を付けます。組み込みと同じ名前を名乗れず、資格情報が別のプロバイダへ渡りません。資格情報の送信先の照合（`receiver`）には、これまでどおりこの ID を含めます。
- プラグインを無効にすると、その定義が一覧から消え、接続は「利用できないプロバイダ」になります。`api` と `command` で同じ動きです。
- 導入時の確認と有効・無効は、プラグインの管理側の仕事として残します。プロバイダの仕組みには持ち込みません。

### 使う側の口：役割ごとの trait

分けるのは役割だけです。話し方（`Protocol`）の実装が、対応する役割の trait を実装します。

```rust
trait LanguageModel  { async fn generate(&self, request) -> Result<Reply>; }
trait EmbeddingModel { async fn embed(&self, texts, purpose) -> Result<Vec<Vector>>; }
trait Synthesizer    { async fn speak(&self, utterance) -> Result<AudioStream>;
                       async fn voices(&self) -> Result<VoiceCatalog>; } // 話者の一覧
trait Transcriber    { async fn transcribe(&self, audio) -> Result<String>; }
```

```rust
impl Provider {
    async fn models(&self, kind: ModelKind) -> Result<Vec<ModelInfo>>;
    fn warm(&self, selection: &ModelSelection);

    // 使えるようにする。Managed なら、ここで起動する
    async fn language(&self, selection: ModelSelection) -> Result<Arc<dyn LanguageModel>>;
    async fn embedding(&self, selection: ModelSelection) -> Result<Arc<dyn EmbeddingModel>>;
    async fn synthesizer(&self, selection: ModelSelection) -> Result<Arc<dyn Synthesizer>>;
    async fn transcriber(&self, selection: ModelSelection) -> Result<Arc<dyn Transcriber>>;
}
```

使う側は、どの話し方かを知りません。

```rust
let voice = provider.synthesizer(selection).await?;
let audio = voice.speak(utterance).await?; // VOICEVOX でも OpenAI でもプラグインでも同じ
```

- 今の `Model`、`Adapter`（`LocalCatalog` を含む）、`PluginProvider`、`model.plugin()`、`is_voicevox()` は、この形に置き換えてなくします。JSON-RPC の処理は `Protocol` の実装の 1 つとして残します。
- 埋め込みの前置きや、一文ずつの読み上げ（プラグインの `streaming_tts`）のような違いは、各実装の中に閉じ込めます。読み上げは常に `AudioStream` を返し、途中で音声を送れない実装は、できた文から順に流します。
- 画像入力の可否や推論の深さは、プラグインも含めて同じ形の情報（`ModelMetadata`）で返します。
- モデル、プラグイン、外部 IO は今までどおり、取り消せるジョブで実行します。導入の完了は、世代番号を照合してから actor に反映します。

### ホストが動かすエンジン

VOICEVOX とプラグインの子プロセスの起動を `local/supervisor` に統合します。起動・異常終了の検知・停止は共通です。資源レベルによるメモリの管理は、使用量の見積もりがあるもの（ホストが導入するエンジン）だけに適用します。

#### VOICEVOX もホストが導入する

llama.cpp などと同じく、ホストが GitHub の `VOICEVOX/voicevox_engine` から取得し、専用の子プロセスとして動かします。利用者が入れた VOICEVOX は、探しも使いもしません。

| 項目 | 扱い |
| --- | --- |
| 入手 | 正式版の `.vvpp`（分割時は `.vvppp` を結合）。中身は zip なので、今の展開処理が使える |
| 検証 | 公開された SHA-256 で照合する（0.26.2 では全ファイルにある） |
| 大きさ | CPU 版で約 2 GB、NVIDIA 版で約 3.6 GB。全話者を含み、話者ごとには分けられない |
| ビルド | CPU、DirectML（Windows）、NVIDIA。推奨は CPU |
| 版 | ene が動作を確認した版の範囲に限る。更新とロールバックは他のエンジンと共通 |
| ポート | 空いているポートを使う。利用者の VOICEVOX（50021）とぶつからない |
| 保護 | API キーに対応しないため、ループバックだけで待ち受ける |
| 規約 | 導入前に利用規約を示して同意を得る。話者ごとの規約とクレジット表記は、話者を選ぶ画面に出す |
| 自分でビルドしたもの | `ENE_HOST_VOICEVOX_ENGINE` で指定する（他のエンジンと同じ） |

別の PC の VOICEVOX や互換エンジンを使う場合は、URL を指定する「VOICEVOX 互換」を選びます。ホストは起動も更新もしません。

これにより、インストール先の探索、環境変数 `VOICEVOX_ENGINE_PATH`、接続の `engine_path` と `use_gpu` は不要になります。

#### モデルの一覧はプロバイダが持つ

今の `local/catalog.rs` の一覧を、プロバイダごとに分けます。土台は特定のモデルを知りません。

| | 受け持ち |
| --- | --- |
| プロバイダ | どのモデルがあるか、どのファイルが要るか（URL と SHA-256）、どう起動するか |
| 土台 | ダウンロード・検証・保存・削除、起動と停止、メモリの管理、おすすめの計算 |

- 一覧の出し方は、クラウドと同じ `Provider::models` です。クラウドは API に問い合わせ、llama.cpp などは自分の一覧を返します。プラグインも同じ形で、ダウンロードするモデルを返せます。
- エンジン自身にはダウンロードさせません。`speech:<名前>`、`SPEECH_MODEL_DIR`、`Launch.model_arg` は削除します。
- プラグインのモデルも HTTPS と SHA-256 を必須とし、利用者がダウンロードを押したときだけ取得します。
- 「おすすめ」は、各プロバイダが示したメモリの目安と順位から、土台が役割ごとに 1 つ選びます。

一覧にないモデルは、プロバイダの画面から追加します。

1. Hugging Face のリポジトリとファイルを指定する。ホストが追加時のコミットと SHA-256 を記録し、ダウンロードして照合する。
2. PC にあるファイルを指定する。ダウンロードも照合もせず、削除しても元のファイルは残す。

#### エンジンはモデルと一緒にダウンロードする

エンジン（llama.cpp などの本体）は、利用者に選ばせません。**モデルが必要とする部品**として扱い、モデルをダウンロードするときに、なければ先に取得します。画面には合計の大きさを出します。

| 場面 | 動き |
| --- | --- |
| 最初のモデルをダウンロードする | エンジンとモデルを続けて取得する |
| 2 つ目以降のモデル | モデルだけを取得する |
| VOICEVOX | モデルは `voicevox` の 1 つだけで、エンジンがその実体 |
| GPU 向けのビルド | 自動で選ぶ。プロバイダの画面の「詳細」で変更できる |
| 更新、削除 | プロバイダの画面で行う。モデルが残っている間は削除できない |

## 設定項目

### 設定は 4 つに分ける

| 層 | 例 | 項目を決めるもの | 値の保存先 |
| --- | --- | --- | --- |
| ホスト全体 | 資源レベル | ホスト | `installed.json` |
| **プロバイダ** | 接続先、認証、API の種類（Chat / Responses） | `ProviderSpec.settings` | `Provider.options_json` |
| **モデル** | 推論の深さ、次元数、言語、キーワード | `ModelInfo.settings` | `ModelSelection.params_json`（割り当てごと） |
| 声 | 話者、速さ、音高、話し方の指示 | `ModelInfo.settings` と話者の一覧 | `Companion.voices`（コンパニオンごと） |

- **プロバイダの設定は「どうつなぐか」、モデルの設定は「どう使うか」** です。接続を 1 つ作れば、その中のどのモデルにも同じ接続先と認証を使います。
- モデルの設定の値は、モデルではなく割り当てに保存します。同じモデルを対話では深く、短い返事では浅く推論させる、といった使い分けができます。
- 声だけは、コンパニオンの個性なのでコンパニオンに保存します。項目を申告する仕組みはほかのモデルと同じです。
- 文脈の長さや画像入力の可否は**モデルの性質**であり、`ModelMetadata` で返します。画像入力だけは割り当ての設定（自動・渡す・渡さない）が常に優先し、無ければ接続先のベンダーの行、それも無ければ同じモデル ID を他のプロバイダがどう記録しているかで決めます。

同じプロバイダでも、モデルによって出る項目は変わります。

| プロバイダ | モデル | モデルの設定 |
| --- | --- | --- |
| OpenAI | 推論モデル | 推論の深さ（選べる段階もモデルごと） |
| OpenAI | 推論しないモデル | なし |
| OpenAI | `gpt-4o-mini-tts` | 話し方の指示 |
| OpenAI | `tts-1` | なし（話者と速さだけ） |
| llama.cpp | 埋め込みモデル | 次元数（選べるモデルだけ） |
| llama.cpp | `qwen3-asr-0.6b` | 言語 |
| speech.cpp | `haas-ja-v1.0-dialogue` | 言語、キーワード |

項目は次の順で決めます。

1. プロバイダがモデルごとの項目を示していれば、それを使う。
2. 示していなければ、`Protocol` の標準の項目を使う。OpenAI 互換のサーバーにある未知のモデルはこれに当たる。
3. どのモデルでも、詳細に「追加のパラメータ（JSON）」を出す。今の `extra_body` と `irodori` に当たる。モデル名や本文など、ホストが決める項目は上書きできない。

### プロバイダの設定項目

| 項目 | 内容 |
| --- | --- |
| 名前 | 表示名 |
| 有効 | 使うかどうか |
| 接続先 | URL。自動で決まるものは入力欄を出さない |
| 認証 | API キー。不要なものは入力欄を出さない |
| 詳細 | プロバイダが申告した項目 |

### 設定項目の定義をホストから渡す

クライアントはプロバイダの名前や、組み込みかプラグインかで画面を変えません。プラグインは `plugin.json` に同じ形で設定項目を書けます。ホストから受け取った項目の定義どおりに入力欄を並べます。プロバイダや設定が増えても、クライアントの変更は不要です。

```proto
message SettingField {
  enum Type {
    TYPE_UNSPECIFIED = 0;
    TYPE_TEXT = 1;
    TYPE_BOOL = 2;
    TYPE_CHOICE = 3;
    TYPE_LIST = 4;
    TYPE_NUMBER = 5;
    TYPE_LONG_TEXT = 6;
  }
  string key = 1;
  string label = 2;
  Type type = 3;
  repeated string choices = 4;
  string default_value = 5;
  // TYPE_NUMBER の範囲と刻み。
  double min = 6;
  double max = 7;
  double step = 8;
}

message RolePreset {
  ModelKind kind = 1;                 // 言語・埋め込み・音声合成・音声認識
  repeated string suggested_models = 2;
}

message ModelInfo {
  string id = 1;
  ModelKind kind = 2;
  string label = 3;
  repeated SettingField settings = 4; // モデルの設定
  bool image_input = 5;               // ここから下はモデルの性質
  uint32 context_window = 6;
  InstallState install = 7;           // ダウンロードが要るモデルだけ
  string license = 8;
  string license_url = 9;
  VoiceCatalog voices = 10;           // 音声合成だけ。GetModel でだけ返す
}

message InstallState {
  enum Status {
    STATUS_UNSPECIFIED = 0;
    STATUS_AVAILABLE = 1;             // 未ダウンロード
    STATUS_QUEUED = 2;
    STATUS_RUNNING = 3;               // ダウンロード・更新中
    STATUS_READY = 4;
  }
  Status status = 1;
  uint64 download_mb = 2;             // 未取得のエンジンを含む
  uint64 memory_mb = 3;
  bool recommended = 4;
  string note = 5;                    // "メモリが不足する可能性があります" など
  uint64 done_mb = 6;                 // 進捗
  string error = 7;                   // 前回失敗した理由
  string version = 8;                 // 入っている版
  string latest_version = 9;          // 新しい版があるとき
}

message ModelSelection {
  Role role = 1;
  string provider_id = 2;
  string model = 3;
  string params_json = 4;             // モデルの設定の値
}
```

作業の役割だけは、`Companion.models` ではなく `Companion.work` に割り当てます。モデルのほかに、プロバイダではない ACP エージェントも選べるためです（[作業の担当](settings-service.md#作業の担当)）。

- `ProviderPreset` は 1 サービス 1 件にし、`repeated SettingField settings` と `repeated RolePreset role_presets` を持たせます。
- `ModelList` は ID の一覧ではなく `repeated ModelInfo` を返します。今は `McpTools` も `ModelList` を返すため、専用の型に分けます。
- 今の `Connection` のうち、モデルのプロバイダは `Provider` に分けます（[ホスト API](#ホスト-api)）。この文書の「接続」は、保存された `Provider` を指します。
- `ModelKind` は今 `ene-rpc` の Rust の型なので、proto の enum に移します。
- モデルの一覧を取得しても種類がわからないサービスでは、割り当てる役割から `ModelKind` を決めます。

### 保存形式

```json
// Provider.options_json：プロバイダの設定だけ
{ "api": "responses" }

// ModelSelection.params_json：モデルの設定だけ
{ "reasoning_effort": "low" }
{ "language": "ja", "keywords": ["ene"] }
```

| 今の設定 | 移動先 |
| --- | --- |
| `api`（Chat / Responses） | プロバイダ（そのまま） |
| `path`（raw の音声認識） | プロバイダ（そのまま） |
| `ModelSelection.reasoning_effort`、`dimensions` | モデルの `params_json` |
| `ModelSelection.image_input` | モデルの `params_json`（性質がわからないモデルだけ） |
| `language`、`keywords` | モデルの `params_json` |
| `extra_body`、`irodori` | 声の `params_json`（[声の設定](#声の設定音声合成)） |
| `engine_path`、`use_gpu` | 廃止。ホストが導入したビルドで決まる |

モデルを変えたときは、新しいモデルにない項目を捨てます。保存時には、申告された項目と範囲で検証します。

**記憶ベクトルの識別も直します。** `memory/vectors` の `Space::of` は `options_json` 全体を識別に使うため、今は関係のない設定を変えても保存済みのベクトルが使えなくなります。プロバイダの設定は含めず、プロバイダ・接続先・モデルと、埋め込みモデルの `params_json` だけで識別します。

## 声の設定（音声合成）

### 今の状態

呼び出しの入口は 1 つですが、設定は統一できていません。共通の設定は速さ・音高・style の 3 つで、意味はエンジンごとに違います。

| エンジン | 速さ | 音高 | style（自由文） |
| --- | --- | --- | --- |
| VOICEVOX | 効く | 効く | **数値なら抑揚、文章なら無視** |
| OpenAI 互換 | 送る | 無視 | 話し方の指示（`instructions`） |
| Irodori-TTS | 送る | 無視 | 声の説明（`caption`） |
| Gemini | 無視 | 無視 | 無視 |
| プラグイン | 渡す | 渡す | 渡す（扱いはプラグイン次第） |

- 音高の範囲（-0.15〜0.15）は VOICEVOX のものです。
- 話者 ID はエンジンと結び付いていません。VOICEVOX の `3` を選んだまま OpenAI に切り替えると、`3` をそのまま送ります。
- エンジン固有の設定（Irodori-TTS の `seed` など）は接続にしか置けず、コンパニオンごとに変えられません。
- 短い発話のキャッシュの鍵に固有の設定が含まれず、設定を変えても前の音声が流れることがあります。
- 共通の処理が `voicevox::SynthHints` など VOICEVOX の型を使っています。

### 方針：設定は統一せず、設定の表し方を統一する

声の設定はエンジンごとに本当に違うため、無理に共通の項目へ押し込みません。共通にするのは次の 3 つだけです。

| 共通 | 理由 |
| --- | --- |
| 話す文（[発話の書き方](#発話の書き方発言の途中で声を変える)のタグを含む） | どのエンジンにもある |
| 話者 | 選び方は同じ（一覧から ID を選ぶ） |
| 速さ | `before_speech` フックが変えるため。対応しないエンジンでは欄を出さない |

残りはモデル固有の `params` とし、ほかのモデルと同じく `ModelInfo.settings` で申告します。今の `pitch` と `style` は、共通の項目から外します。

| エンジン | 申告する `params` の例 |
| --- | --- |
| VOICEVOX | 音高、抑揚、音量 |
| OpenAI | 話し方の指示 |
| Irodori-TTS | 声の説明、ステップ数、シード |
| Gemini | なし |
| プラグイン | `plugin.json` に書いたもの |

```proto
message VoiceCatalog {
  repeated VoiceInfo voices = 1;
  bool custom_voice = 2;             // 一覧にない話者 ID も入力できる
  bool speed = 3;                    // 速さに対応する
}
message VoiceInfo {
  string id = 1;                     // "3"
  string label = 2;                  // "ノーマル"
  string group = 3;                  // "ずんだもん"
}
```

### 保存：声はエンジンとセットで持つ

話者も `params` も特定のエンジンでしか意味を持たないため、エンジンと一緒に保存します。`Character.voice`・`VoiceTuning`・`VoiceOverride` は `Voice` に置き換えます。

```proto
message Voice {
  string provider = 1;     // "voicevox"、"openai"、"acme/acme-tts"
  string model = 2;        // "voicevox"
  string voice = 3;        // "3"
  optional float speed = 4;
  string params_json = 5;  // {"pitch": 0.05, "intonation": 1.2}
}

message Companion {
  repeated Voice voices = 8;          // エンジンごとに 1 つ
}
```

- 話すときは、割り当てた音声合成のプロバイダとモデルに合う `Voice` を使います。なければエンジンの既定の話者で話します。エンジンを切り替えても、元のエンジンの声は残ります。
- 接続の ID ではなくプロバイダの ID で持つため、キャラクターとして別のホストへ配布しても使えます。
- コンパニオンは、キャラクターの声をコピーして持ちます。上書きの仕組みはありません（[ホスト API](../api.md#キャラクターとコンパニオン)）。
- 保存時に、申告された項目と範囲で検証します。エンジンに接続できないときは検証せずに保存し、話すときに範囲外の値を丸めます。
- キャッシュの鍵には `Voice` 全体を含めます。

### 発話の書き方：発言の途中で声を変える

`Voice` はコンパニオンの**普段の声**です。感情・笑い・間のように、発言ごとに変わる表現は LLM が本文に書きます。

発話はツールではなく、LLM の本文を文ごとに区切り、そのまま音声合成モデルへ流しています。このため、本文中のタグを読める音声合成モデルなら、**タグの書き方を LLM への指示に足すだけ**で使えます。ツールの登録や、共通タグからの変換は作りません。

```rust
struct SpeechGuide {
    instructions: String, // LLM への指示に足す文
    markup: Vec<Markup>,  // 表示から取り除く書き方
}

enum Markup {
    Angle,  // <happy>
    Square, // [laughs]
    Emoji,  // 😊
}
```

- `SpeechGuide` は音声合成モデルごとに持ちます。既定値は `ModelInfo` で示し、声の設定の `params` で書き換えられます。OpenAI 互換の未知のモデルでも、利用者が書き方を入力すれば使えます。
- プラグインも同じ形で示せます。
- **音声の書き方に関する指示は、すべて音声合成モデルが持ちます。** ene の共通の指示は、絵文字やタグに触れません。共通の側でモデルごとに指示を足し引きする分岐も作りません。抑揚を制御できないモデルは `instructions` を空にします。絵文字をうまく読めないモデルなら、「絵文字を使わない」もそのモデルの `instructions` に書きます。
- 共通に残すのは、パスや URL を読み上げない、一人称で話すなど、どの音声合成モデルでも変わらない会話の決まりだけです。


必要な変更は次の 3 つだけです。

| 変更 | 内容 |
| --- | --- |
| 指示をモデル側に移す | 音声で話す発言のときだけ、`instructions` をそのまま LLM への指示に足す。空なら何も足さない。共通の `SPOKEN_RESPONSE` からは、絵文字と Markdown の禁止を削除する |
| 表示から除く | チャットの表示・履歴・記憶には、`markup` に当たる部分を除いて出す。書きかけのタグは閉じるまで表示を待つ。履歴に残すと、モデルを変えた後も古いタグをまねるため |
| 途中で切らない | `SpeechChunker` がタグの中で文を区切らないようにする。今は空白や句読点を含むタグが 2 つに割れることがある |

音声への流れは変わらないので、ストリーミングもそのままです。短い発話のキャッシュも、鍵の本文にタグが含まれるため変更は要りません。

VOICEVOX のスタイルや OpenAI の `instructions` のように、本文の外で指定するモデルは対象外です。必要になったら、そのモデルの実装の中でタグを読み替えます。

### 呼び出し

```rust
struct Utterance {
    text: String,       // タグを含む本文
    voice: Voice,       // 話者・速さ・params
    position: Position, // 発話の最初・途中・最後（前後の無音を決める）
    gate: Option<Gate>, // 前の文の再生を待つ
}
```

各エンジンの実装だけが `params` を自分の型に読み替えます。

```rust
#[derive(Deserialize)]
struct VoicevoxParams { pitch: f32, intonation: f32, volume: f32 }

#[derive(Deserialize)]
struct OpenAiParams { instructions: String }
```

`Position` と `Gate` は、今の VOICEVOX の型を共通の場所へ移したものです。使わないエンジンは無視します。

### ほかの役割

- **言語**：呼び出しは統一できています。推論の深さはモデルの設定、API の種類はプロバイダの設定です。
- **埋め込み**：呼び出しは統一できています。前置きと次元数の違いは実装の中で扱います。
- **音声認識**：「音声を渡して文字を受け取る」点は共通ですが、今は設定の効き方に差があります。`keywords` は speech.cpp だけ、`path` は raw だけで使い、raw は `language` を無視します。対応する項目だけをモデルの設定として申告します。

## ホスト API

モデルのプロバイダに関する操作を、新しい `ProviderService` にまとめます。`LocalRuntimeService` は廃止します。

クラウドもローカルも同じ RPC を使います。違いは、プロバイダやモデルに `install` が付くかどうかだけです。クライアントは、付いているときだけダウンロードのボタンを出します。

```proto
service ProviderService {
  rpc List(ProviderQuery) returns (ProviderList);      // 追加できるものと、追加済みのもの
  rpc Put(ProviderChange) returns (Provider);          // 追加・変更。API キーもここで渡す
  rpc Delete(Id) returns (Empty);
  rpc Test(ProviderTest) returns (ProviderTestResult); // 接続テスト

  rpc ListModels(Id) returns (ModelList);
  rpc GetModel(ModelRef) returns (ModelInfo);          // 話者の一覧を含む詳細
  rpc AddModel(CustomModel) returns (ModelInfo);       // 一覧にないモデルを加える

  rpc Install(InstallRequest) returns (Empty);         // 入れる・更新する
  rpc CancelInstall(ModelRef) returns (Empty);
  rpc Uninstall(ModelRef) returns (Empty);
}

message Provider {
  string id = 1;
  int64 revision = 2;
  string type = 3;                    // ProviderSpec.id（"openai" など）
  string name = 4;
  bool enabled = 5;
  string endpoint = 6;
  bool credential_configured = 7;
  string options_json = 8;            // プロバイダの設定の値
  InstallState install = 9;           // ホストが導入するものだけ
  ProviderTestResult last_test = 10;
}
message ProviderQuery {
  bool check_updates = 1;             // 新しい版を調べる
}
message ProviderList {
  repeated ProviderPreset presets = 1; // 追加できるもの
  repeated Provider providers = 2;     // 追加済みのもの
}
message ProviderChange {
  Provider provider = 1;
  optional string secret = 2;         // 指定なしは変更なし、空は削除
}
message ProviderTest {
  string provider_id = 1;
  ModelSelection model = 2;           // 指定なしは接続だけを試す
  Voice voice = 3;
}

// model_id が空なら、プロバイダ自身（エンジン）を指す。
message ModelRef {
  string provider_id = 1;
  string model_id = 2;
}
message InstallRequest {
  ModelRef target = 1;
  string assign_to = 2;               // 完了後に割り当てるコンパニオン。空ならしない
  ModelSelection.Role role = 3;       // 割り当てる役割。作業なら Companion.work に入れる
}
message CustomModel {
  string provider_id = 1;
  ModelKind kind = 2;
  oneof source {
    HuggingFaceFile hugging_face = 3; // リポジトリとファイル
    string path = 4;                  // PC にあるファイル
  }
}
message HuggingFaceFile {
  string repo = 1;
  string file = 2;
}
```

### 今の RPC の移動先

| 今 | 変更後 |
| --- | --- |
| `PutConnection`、`SetCredential` | `Put` |
| `DeleteConnection` | `Delete` |
| `ListProviders`、`CheckUpdates` | `List` |
| `Models` | `ListModels` |
| `Probe` | `Test` |
| `Setup`、`Update` | `Install` |
| `Cancel` | `CancelInstall` |
| `RemoveModel` | `Uninstall` |
| `LocalRuntimeService.Get` | 廃止。おすすめ・進捗・更新の有無は `InstallState` で返す |
| `SetResourceLevel` | `SettingsService.PutResourceLevel`（PC 全体の設定のため） |

`SettingsService` には、MCP・Web 検索・ACP エージェントの接続と、承認・プラグイン・PC 全体の設定・履歴の消去が残ります。内容は [設定の API を作り直す変更計画](settings-service.md) を参照してください。

### 決まり

- エンジンを扱う専用の RPC は作りません。`model_id` を空にした `Install` がエンジンの更新、`Uninstall` がエンジンの削除です。
- GPU 向けのビルドの指定は、プロバイダの設定（`options_json`）です。変更後に `Install` すると入れ替わります。
- 取り消しは `Uninstall` と分けます。兼ねると、取り消しと完了がすれ違ったときに、入れたばかりのものを消してしまうためです。更新の取り消しでは、元の版が残ります。
- `GetModel` は、音声合成のモデルなら話者の一覧も返します。取得に時間がかかることがあるので、`ListModels` では返しません。
- API キーは `Put` で渡すだけで、応答には含めません。記録にも残しません。
- llama.cpp などは URL も API キーも要らないため、**最初から追加済み**として扱います。
- ダウンロードを複数頼まれたら、順番に実行します。1 件ずつ取り消せます。
- 割り当ては完了後にホストが行います。先に割り当てると、ダウンロードが終わるまで会話できません。
- 使用中のモデルを消そうとしたときは、割り当てているコンパニオンの名前を付けてエラーを返します。

## 設定画面

ホストで動かすモデルも、クラウドのモデルと**同じ画面で選びます**。違いは、ダウンロードのボタンが付くことだけです。

```text
対話のモデルを選ぶ
┌──────────────────────────────────────────────┐
│ OpenAI                                       │
│   gpt-…                              [選択]  │
│ llama.cpp（ホストで動作）                    │
│   gemma-4-e2b   導入済み             [選択]  │
│   qwen3.5-4b    おすすめ  3.2 GB  [ダウンロード] │
│   gemma-4-12b   メモリ不足の恐れ 6.9 GB [ダウンロード] │
└──────────────────────────────────────────────┘
```

1. 「ダウンロード」を押すと、その場に進捗が出る。完了すると、その役割に自動で割り当てる。
2. モデルを選ぶと、その下にモデルの設定が出る。
3. プロバイダの画面には、プロバイダの設定だけを出す。GPU 向けのビルド・版・更新・削除と、一覧にないモデルの追加もここに置く。
4. 資源レベルは、PC 全体の設定として「全般」に置く。
5. 声の設定は、コンパニオンの画面に出す。

用途をまとめて選ぶ「この PC で動かすモデル」の画面は廃止します。

## 作業項目

順に、単独で動作を確認できる単位に分けます。

1. モデルの設定を `ModelSelection.params_json` に分け、`options_json` をプロバイダの設定だけにする。`Space::of` の識別も合わせて直し、無関係な設定でベクトルが無効にならないテストを加える。
2. 役割ごとの trait と `Provider` を作り、`Models::model` の分岐を移す。使う側の `adapter`・`plugin()`・`is_voicevox()` の判定を削除する。
3. 組み込みと `plugin.json` から同じ `ProviderSpec` を作り、接続の指定を 1 つの ID にまとめる。`local` を llama.cpp・whisper.cpp・speech.cpp に分ける。プラグインの無効化と、資格情報の送信先が変わらないことのテストを加える。
4. モデルの一覧を各プロバイダに移し、`ModelInfo.install` で返す。ダウンロードを順番待ちにし、エンジンをモデルと一緒に取得する。指定子を削除し、一覧にないモデルの追加を加える。
5. VOICEVOX とプラグインの起動を `local/supervisor` に統合する。
6. VOICEVOX の導入・更新・規約の表示を加え、利用者の VOICEVOX を探す処理を削除する。分割ファイルの結合と検証のテストを加える。
7. 声の設定を `Voice` に置き換え、話者の一覧を `GetModel` で返す。`voices` の選択、範囲の検証、キャッシュの鍵のテストを加える。
8. `SpeechGuide` を加える。表示・履歴・記憶にタグが残らないことと、タグの途中で文を区切らないことのテストを加える。
9. プリセットを 1 サービス 1 件にし、`SettingField` と `ModelInfo` を proto に加える。
10. `ProviderService` を作り、`SettingsService` と `LocalRuntimeService` の RPC を移して、`LocalRuntimeService` を廃止する。API キーが応答と記録に出ないこと、取り消しで導入済みのものが消えないことのテストを加える。
11. 設定画面を定義から作る形にし、モデルの選択とダウンロードを 1 つの画面にまとめる。`local` と VOICEVOX 専用の分岐を削除する。
12. [ローカル推論ランタイム](local-models.md)・[プラグイン拡張](plugins.md)・[ホスト API](../api.md)・[環境設定](../features/setup.md) を更新する。
13. `cargo fmt --all -- --check`、`cargo clippy --workspace`、`cargo nextest run --workspace` を通す。
