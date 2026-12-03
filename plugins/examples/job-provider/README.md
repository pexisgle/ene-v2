# ジョブ形式の LLM プロバイダー

このサンプルはモデル API にジョブを送信し、結果が得られるまで問い合わせる Wasm プラグインです。モデル一覧は `GET /deployments?page=1` で取得を始め、応答の `next_page` をたどります。通信にはマニフェストで指定した `X-Organization` ヘッダーが付きます。生成は `POST /jobs` と `GET /jobs/{id}` に接続します。サーバーが返した途中のテキストは、その時点で ene のクライアントに表示されます。[ゲストの実装](src/lib.rs)

## ビルドと登録

ワークスペースのルートで次のコマンドを実行します。

```sh
cargo build --locked -p job-provider --target wasm32-unknown-unknown --release
cp target/wasm32-unknown-unknown/release/job_provider.wasm plugins/examples/job-provider/provider.wasm
```

設定画面からこのディレクトリをホストプラグインとして登録し、接続のエントリーポイントに `llm` を指定します。マニフェストで許可するサーバーは `http://127.0.0.1:8080` です。Bearer トークンを必要とする場合は接続の認証欄に設定します。ホストがリクエストにトークンを付与します。

## ツールとストリーミング

ゲストは `Operation::Generate` で１回分の会話、ツール定義、モデル名を受け取ります。`GenerationEvent::Text` で途中のテキストを返し、`Finish` で停止理由と利用トークン数を報告します。ジョブ待ちには `http_wait` を使うと、ホストが通信と待機の両方をキャンセルできます。

モデルがツールの実行を要求したときは、呼び出し ID と JSON 引数を `ToolArguments` でホストに返します。ホストはゲストが正常に終わった後で引数と利用可能なツールを照合し、通常の承認手順で実行します。次の `Generate` にはツール結果と、同じ接続・モデル・プラグイン版の前回応答が返した `context` が含まれます。
