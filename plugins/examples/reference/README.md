# 参照プラグイン（デスクトップ）

[main.js](main.js) で、コンパニオンが呼べるツール、見守りの解釈、アバターに触れたときの反応を実演します。ツールは手元からパーティクルを出し（色は [twinkle.wgsl](twinkle.wgsl) のシェーダー）、`loud` のときは声も出します。外部への通信は行いません。

```sh
ene-client --plugin plugins/examples/reference
```

または設定の「端末のプラグイン」の「プラグインを追加・更新」でこのフォルダーを指定します。
ツールはホストへ `plugin.reference.cheer` という `端末能力` として申告され、`plugin.reference` をまとめて許可すると使えます。
API の一覧は [プラグイン拡張の設計](../../../docs/design/plugins.md#クライアントプラグイン) にあります。
