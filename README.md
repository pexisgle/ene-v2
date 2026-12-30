# ene

デスクトップに常駐するキャラクターとの会話から、調査や作業を依頼できる AI コンパニオンです。ホストが会話・記憶・作業を管理し、端末が文字と音声の入出力、知覚、アバターを担当します。

いまは新しい設計で作り直している途中です。動くのはホストの文字の会話と記憶・予定までで、画面のあるデスクトップ（`ene-desktop`）はまだありません。

| | 状態 |
| --- | --- |
| ホスト（`apps/ene-host`）：文字の会話、履歴、端末のペアリング、クラウドと互換 API のモデル | 動く |
| 同梱プラグイン：記憶・心・スキル、予定、画面観測の選別 | 動く |
| 承認の判定（`ene.approval`） | 判定はできる。判定を受ける作業がまだない |
| 作業、確認カード、音声、アバター、デスクトップ、ローカル推論 | これから作る |

目指す姿は [構想・仕様](docs/README.md) に、通信の仕様は [ホスト API](docs/api.md) にあります。どちらも、まだ動かないものを含みます。作る順番は [作り替えの進め方と範囲](docs/architecture.md#作り替えの進め方と範囲) にあります。

## ビルドと起動

`rust-toolchain.toml` の Rust、`just`、`cargo-nextest` を使います。Linux では描画のテストに Vulkan のドライバーが必要です。Nix では `nix develop` で開発シェルを起動できます。

Windows では Visual Studio（または Build Tools）の「C++ によるデスクトップ開発」に加えて、個別のコンポーネント「C++ ATL」（最新の v14x ビルドツール用）を入れてください。wgpu が静的にリンクする DirectX シェーダーコンパイラー（mach-dxcompiler-rs）が ATL を必要とします。

```sh
just verify   # 整形と clippy
just test     # テスト
just run      # ホストを起動する。Ctrl+C で終わる
```

`just run` と `cargo run` は、状態をリポジトリの `target/run/ene-host` に置きます。実行ファイルを直接起動すると、OS 標準のデータ領域の `ene-host/` を使います。

起動するとランタイムフォルダー（既定は状態ディレクトリの `runtime/`）の `connection.json` に、接続先の `endpoint` と、この端末用の `token`・`client_id` を書きます。このファイルは所有者だけが読めます。クライアントはこれを読んで [ホスト API](docs/api.md) につなぎます。Rust からは `crates/ene-client-sdk` を使えます。

モデルの接続先は `PUT /v1/connections/{id}` で登録し、`PUT /v1/models/assignments` で用途に割り当てます。使えるのは OpenAI、OpenAI 互換、OpenRouter、Anthropic、Gemini、さくらの AI、VOICEVOX、Raw STT です。

## ホストの設定

どれも同じ意味のコマンドライン引数があります（`just run --help`）。

| 環境変数 | 用途 |
| --- | --- |
| `ENE_HOST_BIND` | 待ち受けアドレス（既定 `127.0.0.1:0`、空いているポート） |
| `ENE_HOST_STATE_DIR` | 状態ディレクトリ。SQLite データベースと画像を置く |
| `ENE_HOST_RUNTIME_DIR` | `connection.json` を置く、所有者だけが読めるフォルダー |
| `ENE_HOST_CREDENTIALS` | API キーの保存先。`keychain`（既定、OS のキーチェーン）、`file`（状態ディレクトリの所有者限定ファイル。デスクトップのない環境向け）、`memory`（保存せず、ホストの終了とともに忘れる） |
| `ENE_HOST_ASSETS` | キャラクターを読む `assets/` フォルダー |
| `ENE_HOST_ALLOWED_HOSTS` | ループバックのほかに受け付ける `Host` 名。カンマ区切り |
| `ENE_HOST_ALLOWED_ORIGINS` | ブラウザーからの接続を許すオリジン。カンマ区切り |

遠隔から使うときは、[接続保護の設計](docs/design/work.md#5-ホスト接続とアクセス保護境界)にある認証付きの HTTPS 経路を前に置きます。

ホストを止めずに使う管理コマンドもあります。

```sh
ene-host pairings list             # ペアリングの申請を見る
ene-host pairings approve <ID>     # 申請を承認する
ene-host clients list              # ペアリング済みの端末を見る
ene-host clients revoke <端末 ID>  # 端末のトークンを失効させる
```

会話の履歴をすべて消すには、ホストを止めてから `ene-host --reset-history` を実行します。設定と利用量は残ります。バックアップは、ホストを止めて状態ディレクトリごと取得します。

## キャラクターとモーション

既定キャラクターは `assets/characters/<id>/` で管理します。`character.toml` に名前・人格・話し方・会話例を、同じフォルダーにアバターの VRM を置きます。ホストは最初の起動で 1 回だけ、ここからコンパニオンを作ります。`assets/` の変更を試すときは、新しい状態ディレクトリで起動します。

モーションは全キャラクター共通で、`assets/motions/motions.toml` に書きます（[モーションカタログ](docs/design/client.md#5-1-アバターの動きとモーションカタログ)）。

配布の前に、同梱する VRM の再配布条件を確認してください。

## リポジトリの構成

クレートの役割と依存の決まりは [全体アーキテクチャ](docs/architecture.md) にあります。`legacy/` は以前の版で、読むためだけに残しています。ビルドの対象ではありません。

`cargo update` は、公開から 7 日たっていない版を取り込みません（`.cargo/config.toml`）。脆弱性の修正などで急ぐときは、`CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE=allow cargo update <クレート> --precise <版>` で 1 つずつ上げます。
