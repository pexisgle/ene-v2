# ene

デスクトップに常駐するキャラクターとの会話から、調査や作業を依頼できる AI コンパニオンです。ホストが会話・記憶・作業を管理し、デスクトップが文字と音声の入出力、知覚、アバターを担当します。

- [構想・仕様](docs/README.md)
- [ホスト API](docs/api.md)

## ビルドと起動

`rust-toolchain.toml` の Rust、Buf、`cargo-nextest`、それぞれの OS の開発ライブラリを使います。Linux では Clang、LLD、ALSA、Wayland、X11、xkbcommon、Fontconfig、Vulkan が必要です。Nix では `nix develop` で開発シェルを起動できます。

```sh
cargo nextest run --workspace
cargo clippy --workspace
just run
```

`just run-host` でホストだけを立ち上げ、別の端末から `just run-client` で接続することもできます。デスクトップの設定で、対話のプロバイダーを登録し、利用するコンパニオンへモデルと用途を割り当てます。API キーはホストの OS キーチェーンへ登録できます。ヘッドレス運用では、接続で指定した環境変数から資格情報を読み込みます。

| 環境変数 | 用途 |
| --- | --- |
| `ENE_HOST_STATE_DIR` / `ENE_HOST_RUNTIME_DIR` | ホストの状態と、所有者限定の接続情報の保存先 |
| `ENE_HOST_HEADLESS_CREDENTIALS` / `ENE_HOST_CREDENTIAL_FILE` / `ENE_HOST_SESSION_CREDENTIALS` | OS キーチェーンがないヘッドレス環境向けの所有者限定ファイル保管・メモリ保管 |
| `ENE_HOST_BIND` | 待ち受けアドレス（既定 `127.0.0.1:0`。非ループバック指定時も Bearer 認証と Host/Origin 検証を維持） |
| `ENE_HOST_ALLOWED_HOSTS` | 外部認証を備えたリバースプロキシで許可するホスト名 |
| `ENE_HOST_CONNECTION` | デスクトップが読む保護された接続ファイル |
| `ENE_DESKTOP_WORKSPACE` | デスクトップの既定の作業フォルダー |
| `ENE_VOICEVOX_ENGINE` | ホストから自動起動するローカル VOICEVOX Engine の実行ファイル |
| `ENE_HOST_DEVICE_CAPABILITIES` | ホスト側で許可する端末能力。カンマ区切り |
| `ENE_DESKTOP_ASSETS` / `ENE_DESKTOP_MODEL` | アバターのアセットディレクトリと VRM の上書き |

遠隔接続は、[接続保護の設計](docs/design/work.md#ホスト接続とアクセス保護境界)の認証済み HTTPS 経路を用意し、接続情報の `endpoint` にその `/rpc` URL を指定します。SQLite データベースを含む状態ディレクトリのバックアップは、ホストを停止してディレクトリごと取得します。

拡張には MCP（stdio / Streamable HTTP）と [プラグイン SDK](crates/ene-plugin/) を使います。Windows でインストーラーを作るには `just installer-windows` を実行します。公開配布前に同梱 VRM の再配布条件を確認してください。

### デスクトップの起動と初回設定

`ene-client` はアバターを同じプロセス内の描画スレッドで動かします。Windows インストーラーには `ene-client.exe` と `ene-host.exe` が入ります。

`ene-client` は、接続先が指定されていなければ同じディレクトリの
`ene-host` を必要に応じて起動します。認証情報が必要なプロバイダーではホストの
OS キーチェーンへキーを保存します。初回画面で接続とモデルを選ぶと、疎通確認後に
対話・作業・安全判定の初期モデルを登録します。用途別の割り当ては設定で変更できます。モデル一覧の取得と、割り当てた用途の疎通確認は別の操作です。
VOICEVOX は一覧のスタイル ID を読み上げ用途に割り当てます。Google Agent Platform のプロジェクトを指定する場合は接続の詳細設定に `{"project_id":"my-project","location":"global"}` を入力します。
`--connection` で別のホストを選択でき、`--connect-only` でローカルの自動起動を止められます。
`--config-dir` で端末設定とアバター配置の保存先を指定できます。

以前の版を利用していた場合は、新しい空のディレクトリを `ENE_HOST_STATE_DIR` に指定してください。以前の版の状態ディレクトリはバックアップとして保管できます。

Windows と StatusNotifierItem 対応の Linux では、タスクトレイから対話、設定、
音声切り替え、アバター位置のリセット、終了を操作できます。会話ウィンドウを閉じるか、トレイで「ene を終了」を選ぶとデスクトップが終了します。
そのデスクトップが起動したローカルホストも既定では終了します。「設定」→「この端末」→「自動起動したホストも一緒に終了」をオフにすると、ホストの稼働を続けられます。独立して立ち上げたホストは稼働を続けます。期限を迎えた予定は、ホストや対話モデルが復帰するまで保存されます。
アクティブ端末はコンパニオンごとに選択できます。Windows と X11 の画面取得・入力は
設定の「この端末の画面取得と操作」で有効にできます。Wayland の画面取得では、
その都度デスクトップの共有ポータルで送信対象を選びます。画面は作業モデルへ送信されます。
クリック・スクロール・文字入力・キー操作には、その作業で取得した直近の画面が必要です。

端末専用の Wasm プラグインは、設定の「端末プラグイン」または `ene-client --plugin <フォルダー>` で読み込みます。
見守りが有効な間、知覚プラグインは前面ウィンドウの観測を端末内で解釈できます。
体の拡張は `body.plugin.<パッケージ ID>.<エントリーポイント ID>` をホストの
`ENE_HOST_DEVICE_CAPABILITIES` に追加すると使えます。宣言にはパッケージのダイジェストが含まれ、
アクティブ端末と承認済み引数に結び付けられます。使用例は [参照プラグイン](examples/plugins/reference/) にあります。

### 作業モデルのツール

デスクトップの設定で作業フォルダーを選ぶと、その端末をアクティブにしているコンパニオンが、
ホストで許可されたファイル操作を使用できます。`work.read`、`work.grep`、`work.find`、
`work.ls` は読み取り用です。`work.write` と `work.edit` で既存ファイルを変更する場合は
読み取り時の内容リビジョンを指定します。すべての端末操作にホストの承認ポリシーが適用されます。

検索接続は Mwmbl、SearXNG、Brave Search、Tavily、Exa から一つを有効にできます。
MCP 接続は一覧を取得し、作業モデルに公開するツール名を選びます。接続ごとに全ツールの公開も選択できます。

#### ホスト側のワークスペース

ホスト起動時に `ENE_WORKSPACE` を作業ディレクトリに設定すると、組み込みの
`read`、`search`、`edit`、`write` が作業モデルに公開されます。`write` は
新規作成、`edit` は既存ファイルの一意なテキストを置換します。

`shell` を使う場合は、作業ディレクトリの外に置いた JSON ファイルを
`ENE_WORKSPACE_TASKS` で指定します。キーはタスク名、値は実行ファイル名と固定引数の配列です。
コマンドは登録時に指定したアカウント権限で、作業ディレクトリをカレントディレクトリとして実行されます。

```json
{
  "test": ["cargo", "nextest", "run", "--workspace"],
  "status": ["git", "status", "--short"]
}
```

### ローカル履歴の消去

自動起動を管理するデスクトップでは、設定から会話・作業履歴と記憶を消去できます。
消去対象はこの版で使用中の状態ディレクトリにある履歴です。ホスト停止中の操作には、同じ状態ディレクトリを指定して `ene-host --reset-history` を実行します。
コンパニオン、プロバイダー、資格情報、承認ポリシー、予定は保持します。
