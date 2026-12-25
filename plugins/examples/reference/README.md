# 参照プラグイン（デスクトップ）

[main.js](main.js) で、コンパニオンが呼べるツール、見守りの解釈、アバターに触れたときの反応を実演します。ツールは手元からパーティクルを出し（色は [twinkle.wgsl](twinkle.wgsl) のシェーダー）、`loud` のときは声も出します。外部への通信は行いません。

```sh
ene-client --plugin plugins/examples/reference
```

または設定の「端末のプラグイン」の「プラグインを追加・更新」でこのフォルダーを指定します。
ツールはホストへ `plugin.reference.cheer` という `端末能力` として申告され、`plugin.reference` をまとめて許可すると使えます。
使える API は [main.js](main.js) と、端末側の実装 `apps/ene-client/src/plugins/` で確かめてください。端末のプラグインは、[これからの設計（未実装）](../../../docs/design/plugins.md#1-基本方針プラグイン基盤は-host-に-1-つだけ完全差し替え可能な境界)では端末が束ねる `Node` 機能へ置き換わります。
