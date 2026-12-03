# さくらの AI Engine

[マニフェスト](manifest.json) で対話・埋め込み・音声認識に Rig を指定しています。[音声合成のエントリーポイント](src/lib.rs) は、さくらの `/tts/v1` で話者一覧を取得し、音声を合成します。クエリーの作成と WAV の逐次読み取りには [VOICEVOX 互換 API の共通実装](../../shared/voicevox-api/src/lib.rs) を使います。

このディレクトリで次のコマンドを実行すると、さくらの `provider.wasm` を再ビルドできます。

```sh
./build-wasm.sh
```
