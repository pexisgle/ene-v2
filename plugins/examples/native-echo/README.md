# ネイティブ拡張の例

[Rust のソース](src/lib.rs) で ene の C ABI を実装した `.so`/`.dll` と、それを呼ぶ [main.js](main.js) です。

```sh
cargo build --release -p native-echo
cp target/release/libnative_echo.so plugins/examples/native-echo/   # Windows は native_echo.dll
ene-client --plugin plugins/examples/native-echo
```

拡張は ene が起動する拡張用プロセスに読み込まれ、`ene.native.call` と `ene.native.on` で JavaScript とつながります。
ABI の定義は [extension.rs](../../../crates/ene-platform-os/src/extension.rs) の冒頭にあります。
