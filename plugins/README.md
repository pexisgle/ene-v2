# ene のプラグイン

| 目的 | 場所 |
| --- | --- |
| 初回設定に並ぶプロバイダーを変更する | [bundled/](bundled/) の各 `manifest.json` |
| さくらの音声合成を変更する | [Rust ソース](bundled/sakura/src/lib.rs) と [ビルド手順](bundled/sakura/) |
| VOICEVOX の音声合成を変更する | [Rust ソース](bundled/voicevox/src/lib.rs) と [ビルドスクリプト](bundled/voicevox/build-wasm.sh) |
| 両者で使う話者一覧・音声合成の通信処理を変更する | [VOICEVOX 互換 API の共通実装](shared/voicevox-api/src/lib.rs) |
| ジョブを作成して生成結果をストリーミングする API を実装する | [job-provider](examples/job-provider/) |
| OpenRouter への HTTP 通信を Wasm で実装する | [openrouter-wasm](examples/openrouter-wasm/) |
| 端末の知覚やキャラクター動作、ホストのフックを実装する | [reference](examples/reference/) |

Rig に処理を任せるプロバイダーはマニフェストだけで定義できます。Rust で実装するプラグインは同じフォルダーの `Cargo.toml` と `src/lib.rs` からビルドします。ene の配布物には `bundled/<ID>/manifest.json` と、そこで指定した実行ファイルが入ります。

SDK は [crates/ene-plugin](../crates/ene-plugin/)、音声の通信契約をテストするゲストは [SDK のテスト用フィクスチャ](../crates/ene-plugin/tests/fixtures/speech/) にあります。
