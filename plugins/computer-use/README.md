# 画面操作（デスクトップ）

コンパニオンが、この端末のほかのアプリの画面を読み、操作できるようにする同梱のプラグインです。Windows と Linux（X11）では [cua-driver](https://github.com/trycua/cua)、Linux（Wayland）では [computer-use-linux](https://github.com/agent-sh/computer-use-linux) を子プロセス（MCP サーバー）として動かします。

- 初期値はオフです。設定の「端末プラグイン」で有効にすると、その環境に必要なプログラムだけを、[plugin.json](plugin.json) に固定した版・大きさ・SHA-256 でダウンロードします。
- ツールは `plugin.computer-use.<ツール>` という `端末能力` として申告されます。ホストで `plugin.computer-use` を許可するまで使えません。
- 裏からの操作を受け付けない窓（ゲームやキャンバス）のために、Windows では `play` ツールも申告します。本物のマウスとキーで前面の窓を操作し、操作の直前に相手を確かめ、結果に画像を添えます（[前面で操作する（play）](../../docs/design/computer-use.md#前面で操作するplay)）。
- [main.js](main.js) が、実行の直前に ene 自身とその子プロセスへの操作、相手がわからない操作、前面に出す操作、承認カードや設定を表示している間の操作を断ります。
- ライセンスは [LICENSE-cua-driver.txt](LICENSE-cua-driver.txt) と [LICENSE-computer-use-linux.txt](LICENSE-computer-use-linux.txt) です（どちらも MIT）。

仕組みは [プラグイン拡張の設計](../../docs/design/plugins.md#クライアントプラグイン) と [画面操作をクライアントプラグインにする変更計画](../../docs/design/computer-use.md) にあります。
