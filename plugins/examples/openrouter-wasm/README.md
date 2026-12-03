# OpenRouter を Wasm から呼ぶ例

[Rust ソース](src/lib.rs) がモデル一覧の取得と生成要求の転送を担当します。[マニフェスト](manifest.json) で OpenRouter の接続先と利用する上流プロバイダーを指定します。

リポジトリのルートでビルドし、設定画面のホストプラグイン追加でこのフォルダーを選びます。

```sh
cargo build --release --locked -p openrouter-wasm --target wasm32-unknown-unknown
cp target/wasm32-unknown-unknown/release/openrouter_wasm.wasm plugins/examples/openrouter-wasm/provider.wasm
```
