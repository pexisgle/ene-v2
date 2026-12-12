# ローカル推論ランタイムの設計

この文書では、ホストが自分で導入・起動・更新するローカル推論ランタイムをまとめます。利用者は「設定」→「接続」→「ローカルモデル」で用途を選ぶだけで、埋め込み・「目」・対話や作業・音声認識をホストの手元のハードウェアで動かせます。ene は常駐するソフトなので、ローカルモデルも普通のアプリ程度の資源に収まることを優先します。

## 構成

```
ene-host
  local/catalog     導入できるサーバー（llama.cpp / whisper.cpp / speech.cpp）とモデルの一覧
  local/hardware    メモリ・ディスク・GPU（NVIDIA・AMD・Intel・Apple Silicon）の検出と使用量の計測
  local/budget      資源レベルごとに、モデルが使ってよいメモリと保持時間
  local/recommend   ハードウェア・資源レベル・用途から、ビルドと用途別モデルを選ぶ純粋関数
  local/source      GitHub Releases と Hugging Face から URL と SHA-256 を解決
  local/download    再開可能なダウンロード、SHA-256 検証、安全な展開
  local/supervisor  モデルごとのサーバー子プロセスの起動・停止・入れ替え
```

- llama.cpp の `llama-server` が対話・画像入力・埋め込みと Qwen3-ASR による音声認識を、whisper.cpp の `whisper-server` が Whisper による音声認識を、speech.cpp（`nyosegawa/speech.cpp`）の `speech serve` が対話用に調整された日本語音声認識モデルを担当します。いずれもホストの子プロセスとして動き、ホストは OpenAI 互換 API（音声認識は llama.cpp と speech.cpp が `/v1/audio/transcriptions`、whisper.cpp が `/inference`）で話します。リリースに `llama-server` がなく統合された `llama` だけがある場合は `llama serve` として、speech.cpp も同様に `speech serve` として起動します。
- 接続は `adapter` が `local`、`endpoint` が固定値 `local://ene` の 1 件（ID `ene-local`）です。実際のポートは起動のたびに変わるため接続には含めず、埋め込みベクトルの空間や資格情報が再起動で失われないようにします。
- モデル ID はカタログの ID（例 `gemma-4-e2b`）で、「モデル割り当て」でも通常の接続と同じように選べます。
- 使えるのはカタログのモデルだけです。どのエンジンで動かすかはカタログが決め、モデル名から推測しません。
- モデルを解決するとき、どう話すか（OpenAI 互換・ネイティブ・VOICEVOX・プラグイン・raw・ホストのエンジン）を `model::Adapter` に一度だけ決めます。会話・記憶・音声はこの値で処理を選び、接続の種類の文字列やモデル名を調べません。事前起動も、使うモデルを解決するだけで、ホストのエンジンなら起動し、VOICEVOX なら話者を読み込みます。

## モデル

すべて Hugging Face の公式 GGUF を、リポジトリのコミットと SHA-256・サイズで固定しています（2026-12-05 時点）。

| ID | 用途 | 量子化（ダウンロード） | ライセンス |
| --- | --- | --- | --- |
| `embeddinggemma-2` | 埋め込み（768 次元、既定） | Q8_0（約 0.3 GB） | Apache-2.0 |
| `qwen3-embedding-0.6b` | 埋め込み（1024 次元） | Q8_0（約 0.6 GB） | Apache-2.0 |
| `qwen3.5-0.8b` | 目（軽量） | Q8_0 + 画像（約 0.9 GB） | Apache-2.0 |
| `gemma-4-e2b` | 目・対話 | Q4_0 + 画像（約 3.2 GB） | Apache-2.0 |
| `qwen3.5-4b` | 目・対話 | Q4_K_M + 画像（約 3.2 GB） | Apache-2.0 |
| `gemma-4-e4b` | 目・対話 | Q4_0 + 画像（約 4.8 GB） | Apache-2.0 |
| `gemma-4-12b` | 目・対話 | Q4_0 + 画像（約 6.9 GB） | Apache-2.0 |
| `gemma-4-26b-a4b` | 目・対話（MoE） | Q4_0 + 画像（約 14.4 GB） | Apache-2.0 |
| `qwen3.6-35b-a3b` | 目・対話（MoE） | Q4_K_M + 画像（約 19.7 GB） | Apache-2.0 |
| `whisper-base` / `whisper-small` / `whisper-large-v3-turbo` | 音声認識 | Q5（0.06〜0.55 GB） | MIT |
| `qwen3-asr-0.6b` | 音声認識（llama.cpp） | Q8_0 + 音声（約 1.0 GB） | Apache-2.0 |
| `qwen3-asr-1.7b` | 音声認識（llama.cpp） | Q8_0 + 音声（約 2.5 GB） | Apache-2.0 |
| `parakeet-tdt-ctc-0.6b-ja-dialogue` | 音声認識（speech.cpp） | Q8_0（約 0.7 GB） | CC-BY-4.0 |
| `haas-ja-v1.0-dialogue` | 音声認識（speech.cpp） | Q8_0（約 0.7 GB） | Apache-2.0 |

### 音声認識のモデル

whisper.cpp の公式配布には CPU と CUDA（Windows）のビルドしかなく、Vulkan・ROCm 版は自分でビルドしたものか、利用者の少ない個人の配布物しかありません。報告では Vulkan で CPU の 10 倍前後速くなりますが、ene は検証できない配布物を導入しないため、AMD・Intel・Apple の GPU では llama.cpp で動く Qwen3-ASR を使います。導入済みの llama.cpp のビルド（Vulkan・ROCm・SYCL・CUDA・Metal）がそのまま使えます。

日本語では、第三者の比較（Ruby-ASR の論文、CommonVoice・JSUT、テレビ等の音声）で Qwen3-ASR-1.7B が Whisper large-v3 / turbo と同等以上で、特に話し言葉や雑音のある音声で誤りが少なく、0.6B は turbo より劣ります。FLEURS のように turbo の方がよい結果もあります。Canary・Voxtral は日本語に対応せず、ReazonSpeech と SenseVoice は llama.cpp で動かないため候補にしていません。Parakeet の通常版も日本語を対象にしていませんが、対話向けに日本語へ調整された `parakeet-tdt-ctc-0.6b-ja-dialogue` と `haas-ja-v1.0-dialogue` は speech.cpp で動くため候補に入ります。どちらも 0.6B でメモリの目安は 1 GB 弱、相づちを含む話し言葉の書き起こしに強く、GPU がなくても CPU で使えます。

音声認識は話している途中にも繰り返し呼ばれるため、CPU に置くのはメモリの目安が 1.5 GB 以下のモデルに限ります。GPU の予算に収まらない CPU だけの PC では、qwen3-asr-1.7b を推奨しません。llama-server の応答の先頭に付く `language Japanese<asr_text>` はホストが取り除き、prompt はそのまま返ってくる不具合があるため送りません。speech.cpp は独自の Vulkan・Metal ビルドでどの GPU でも動き、モデルを位置引数で受け取るため、ホストは重みをダウンロードせず speech.cpp 自身に解決させます。

埋め込みモデルは問い合わせと文書で異なる前置き（EmbeddingGemma は `task: search result | query: ` と `title: none | text: `）を前提に学習されているため、ホストは記憶の検索語と保存する文書にそれぞれの前置きを付けます。

## 資源レベル

用途を二つの層に分けます。埋め込みと「目」は機能が有効な間たびたび呼ばれるため**常駐**させ、対話・作業と音声認識は**使うときだけ**読み込みます。資源レベルはそれぞれの層が使ってよい量を決めます。

| | 控えめ（既定） | 標準 | 積極 |
| --- | --- | --- | --- |
| 常駐: メモリ | RAM の 10%（1〜2 GB） | RAM の 15%（1.5〜4 GB） | RAM の 20% |
| 常駐: GPU | 使わない | VRAM の 20% | VRAM の 35% |
| 使うときだけ: メモリ | RAM の 25%（空き − 2 GB 以内） | RAM の 35%（空き − 2 GB 以内） | RAM の 50%（空き − 1 GB 以内） |
| 使うときだけ: GPU | VRAM の 50% | VRAM の 65% | VRAM の 85% |
| 使い終わったモデルを保つ時間 | 3 分 | 10 分 | 30 分 |
| 計算スレッド | コアの半分（最大 4） | コアの半分（最大 6） | コアの半分 |

- 控えめでは常駐モデルが GPU を一切占有しません。16 GB の PC なら EmbeddingGemma 2（約 0.4 GB）と Qwen3.5 0.8B（約 1.1 GB）が CPU に常駐し、対話モデルは GPU に収まるときだけ使う間だけ載ります。
- 推奨は、層ごとの予算に収まるモデルのうち最も好ましいものです。収まらない用途は推奨せず、クラウドの併用や資源レベルの変更を案内します。利用者が選んだモデルは予算を超えても尊重し、使うときに他のモデルと入れ替える旨を表示します。Apple Silicon の統合メモリは一つの予算として数えます。
- 常駐モデルも 30 分使われなければ止め、機能を切ったときにメモリを返します。
- 使うときだけのモデルを起動するときは、その時点の空きメモリ（止められる他のモデルを含む）を確かめ、足りなければ起動せずに理由を返します。
- 設定画面には動作中のモデルごとの実際のメモリ使用量を表示します。

## 起動引数

すべてのサーバーは `127.0.0.1` の空きポートで待ち受け、llama.cpp には起動ごとに生成した API キーを渡します。そのうえで、常駐ソフトとして目立たないように次の引数で起動します。

- `--prio -1 --poll 0`: 低い優先度で動き、待機中に CPU を回しません。
- `-np 1 --cache-ram 0 --load-mode mmap`: 同時処理を 1 つにし、既定で 8 GiB まで取るプロンプトキャッシュを持たず、重みはシステムが回収できる形で読み込みます。
- `-t`: 常駐モデルは 2 スレッド、それ以外は資源レベルの上限まで。
- CPU に置くモデルは `--device none -ngl 0`（画像処理も CPU）。GPU に置くモデルは `-fit on --fit-target <余白>` で、資源レベルに応じた VRAM を他のアプリのために残すよう llama.cpp に層数を合わせさせます。
- 埋め込み: `--embedding`、文脈と一括処理 2048。目: 文脈 4096、`--image-max-tokens 280`。音声認識（Qwen3-ASR）: 音声の投影器、文脈 4096、KV キャッシュは量子化しません。対話: 文脈 8192、KV キャッシュ `q8_0`。Qwen3.5 は `-rea off` で考えずに答えさせます。
- whisper-server: `-bo 1`（候補を 1 つにして復号の状態を減らす）と `-fa`（flash attention で計算バッファを減らす）。推奨と起動のどちらでも、CUDA ビルドがあり使うときだけの GPU の予算に収まるときだけ GPU に置き、それ以外は `-ng` を渡して CUDA ビルドでも GPU を使わせません。whisper.cpp は重みのほかに 30 秒分のエンコーダーの計算バッファや復号のキャッシュをモデルの構造に応じて持つため、量子化した小さいファイルではメモリの目安がダウンロードサイズの 2 倍前後になります。

## 入手と検証

- llama.cpp の正式版（`vX.Y.Z`）にはバイナリがなく、対応するビルド番号を書いた `nightly-tag.txt` だけが付きます。ホストは最新の正式版の `nightly-tag.txt` を SHA-256 で確かめて読み、その `bNNNN` ビルドからプラットフォームとバックエンドに合う資産を選びます。whisper.cpp は正式版にバイナリがないため、合う資産を持つ最新のリリースを使います。資産に公開された SHA-256（`digest`）がない場合は導入しません。
- ビルドの選択（x64 と arm64）:

  | GPU | おすすめ | ほかに選べるビルド |
  | --- | --- | --- |
  | Apple Silicon | Metal | CPU |
  | NVIDIA（Windows は CUDA 12.4 以上、Linux は 12.8 以上のドライバー） | CUDA（ドライバーが対応する最新の CUDA 版と CUDA ランタイム） | Vulkan・CPU |
  | AMD（単体 GPU） | Vulkan | ROCm（HIP ランタイムがあるとき）・CPU |
  | Intel | Vulkan | SYCL（Windows）・CPU |
  | 内蔵 GPU・その他 | Vulkan | CPU |

  Vulkan は GPU のドライバーだけで動くため、AMD と Intel でも既定にします。ROCm と SYCL は配布物の外のランタイムに頼る部分があるため（ROCm は Windows で rocBLAS、Linux で ROCm 一式。SYCL の Linux 版は同じ版の oneAPI。Windows 版は同梱）、選んだときだけ導入します。導入後に `--list-devices` でそのビルドの GPU が見えなければ破棄し、Vulkan（なければ CPU）に切り替えます。OpenVINO（Intel の CPU・GPU・NPU）と Adreno 向け OpenCL のビルドもありますが、使う機器を環境変数で選ぶ必要があるか対象が限られるため、今は使いません。セットアップをやり直しても、選び直さない限り導入済みのビルドを使い続けます。
- GPU の検出: NVIDIA は `nvidia-smi`、それ以外は Linux の `/sys/class/drm`（PCI ベンダーと AMD の専用メモリ）、Windows のディスプレイアダプターのレジストリ（ドライバー名とメモリ）から読みます。専用メモリが 2 GB 未満のものと Intel の Arc 以外は内蔵 GPU とみなし、メインメモリと一つの予算で数えます。導入後は llama.cpp 自身の報告（Vulkan の `uma` を含む）で置き換えます。Intel Arc の Linux でのメモリ量は導入後にわかります。
- whisper.cpp は Windows（CPU・CUDA）と Linux（CPU）のビルドを導入します。AMD・Intel の GPU 向けビルドは配布されていないため、その環境では CPU で動かし、GPU で音声認識をしたい場合は Qwen3-ASR を推奨します。macOS では `ENE_HOST_WHISPER_SERVER` でサーバーを指定します。
- speech.cpp は Linux と Windows（CPU・Vulkan）と macOS（Metal）のビルドを導入します。Vulkan と Metal でどの GPU でも動くため、speech.cpp のモデルは GPU の有無を問わず候補になります。
- VOICEVOX は GitHub の `VOICEVOX/voicevox_engine` から CPU 版を導入します（Windows x64・Linux x64/arm64・macOS）。大きな版は複数の部品に分かれているため、つなげてから展開します。全話者を含むエンジンを 1 つのモデル `voicevox` として扱い、話者は声として選びます。鍵を受け付けないため 127.0.0.1 だけで待ち受けます。GPU 版は使いません（作者が CPU 版をおすすめしているため）。利用者が入れた VOICEVOX は探さず、別の PC の VOICEVOX は「VOICEVOX 互換」の接続で URL を指定します。
- モデルはカタログに書いたコミットの URL から取得し、カタログの SHA-256 とサイズで照合します。Hugging Face が報告する SHA-256 が異なる場合は取得しません。
- ダウンロードは `<名前>.partial` に書き、途中から再開できます。サイズと SHA-256 が一致したときだけ本来の名前に置き換えます。リダイレクトは HTTPS かつホストが到達してよいアドレスに限ります。
- 展開は一時フォルダーで行い、フォルダーの外を指す項目やリンクを拒否します。サーバーの `--version` が動くことを確かめてから切り替えます。

## 更新とロールバック

「更新を確認」で各サーバーの最新ビルドを調べ、「更新する」で新しい版を別フォルダーへ導入します。起動確認に失敗した版は破棄し、導入済みの版を使い続けます。切り替えた後も直前の版を 1 つ残し、それより古い版は削除します。切り替え時には古いビルドで動いているサーバーを止め、次の利用で新しいビルドから起動します。

## 実行

- サーバーは最初の利用時に起動します。使うときだけのモデルは資源レベルの保持時間が過ぎると止め、予算を超えて起動するときは最も長く使われていないものから止めます。常駐モデルはこの入れ替えの対象外です。
- 資源レベルを変えると動作中のサーバーを止め、次の利用で新しい予算のもとで起動します。
- 子プロセスはプロセスグループ（Windows はジョブオブジェクト）に入れ、ホストの終了時に一緒に止めます。環境変数は許可したものだけを渡します。

## ジョブとアクター

セットアップと更新は同時に 1 つだけ実行するキャンセル可能なジョブです。ダウンロードと展開はアクターの外で進め、終わった結果（接続の作成とコンパニオンへの割り当て）だけをアクター上で適用します。適用の前に世代番号でジョブがまだ有効かを確かめ、キャンセルや置き換えの後に届いた結果は捨てます。進行状況は `ProviderService.ListModels` の各モデルの導入状態で取得し、資源レベルは `SettingsService.PutResourceLevel` で変えます。

## 保存場所と環境変数

| 場所 | 内容 |
| --- | --- |
| `<状態ディレクトリ>/local/installed.json` | 導入済みのサーバーとモデル、資源レベル |
| `<状態ディレクトリ>/local/runtimes/<サーバー>/<版>-<バックエンド>/` | サーバーの実行ファイル |
| `<状態ディレクトリ>/local/models/<モデル ID>/` | モデルのファイル |

| 環境変数 | 用途 |
| --- | --- |
| `ENE_HOST_LOCAL_DIR` | 上記 `local/` の代わりに使う絶対パス（大容量ディスク向け） |
| `ENE_HOST_LLAMA_SERVER` / `ENE_HOST_WHISPER_SERVER` / `ENE_HOST_SPEECH_SERVER` / `ENE_HOST_VOICEVOX_ENGINE` | 自分でビルドしたサーバーの絶対パス。指定するとダウンロードせずに使う |

`--reset-history` はローカルランタイムを消しません。

## 用途との対応

| 設定画面の用途 | 割り当てる役割 | 層 |
| --- | --- | --- |
| 埋め込み | 埋め込み（次元数はカタログの値） | 常駐 |
| 目 | 知覚評価（画像入力あり） | 常駐 |
| 対話・作業・整理 | 対話・作業・記憶の整理（安全判定を個別に割り当てていなければ作業のモデルを使う） | 使うときだけ |
| 音声認識 | 音声認識 | 使うときだけ |
